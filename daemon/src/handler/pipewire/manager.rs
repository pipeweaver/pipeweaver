use crate::handler::pipewire::components::application::{
    ApplicationManagement, get_application_type,
};
use crate::handler::pipewire::components::defaults::DefaultHandlers;
use crate::handler::pipewire::components::filters::FilterManagement;
use crate::handler::pipewire::components::links::LinkManagement;
use crate::handler::pipewire::components::load_profile::LoadProfile;
use crate::handler::pipewire::components::physical::PhysicalDevices;
use crate::handler::pipewire::components::volume::VolumeManager;
use crate::handler::pipewire::ipc::IPCHandler;
use crate::handler::primary_worker::WorkerMessage::{ManagerStopped, TransientChange};
use crate::handler::primary_worker::{ManagerMessage, WorkerMessage};
use crate::servers::http_server::MeterEvent;
use enum_map::{EnumMap, enum_map};
use log::{debug, error, info, warn};
use pipeweaver_ipc::commands::{
    Application, AudioConfiguration, PWCommandResponse, PhysicalDevice, PhysicalDevicePort,
};
use pipeweaver_pipewire::{
    ApplicationNode, DeviceNode, Direction, MediaClass, NodeTarget, PipewireMessage,
    PipewireReceiver, PipewireRunner,
};
use pipeweaver_profile::Profile;
use pipeweaver_shared::{AppTarget, DeviceType, FilterConfig, Mix, PortDirection};
use std::collections::HashMap;
use std::future::Future;
use std::thread;
use std::time::Duration;
use strum::IntoEnumIterator;
use tokio::select;
use tokio::sync::mpsc::Sender;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use ulid::Ulid;

type StdRecv = std::sync::mpsc::Receiver<PipewireReceiver>;

/// Resolves only when the Pipewire thread has flagged that it exited.
async fn wait_for_exit(exit: &mut watch::Receiver<bool>) {
    let res = exit.wait_for(|exited| *exited).await.map(|_| ());
    if res.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Races a future against the Pipewire-exited flag.
async fn or_exit<T>(exit: &mut watch::Receiver<bool>, fut: impl Future<Output = T>) -> Option<T> {
    select! {
        _ = wait_for_exit(exit) => None,
        result = fut => Some(result),
    }
}

/// A helper macro for the above
macro_rules! guard {
    ($exit:expr, $fut:expr, $flag:ident) => {
        match or_exit($exit, $fut).await {
            Some(value) => value,
            None => {
                debug!("Pipewire exited while waiting on a handler");
                $flag = true;
                break;
            }
        }
    };
}

pub(crate) struct PipewireManager {
    command_receiver: mpsc::Receiver<ManagerMessage>,
    worker_sender: Sender<WorkerMessage>,
    ready_sender: Option<oneshot::Sender<()>>,

    pub(crate) pipewire: Option<PipewireRunner>,
    pub(crate) clock_rate: Option<u32>,
    pub(crate) default_source: Option<NodeTarget>,
    pub(crate) default_target: Option<NodeTarget>,

    pub(crate) profile: Profile,
    pub(crate) source_map: HashMap<Ulid, EnumMap<Mix, Ulid>>,

    // Maps the connection of a PassThrough filter to a Physical Source id
    pub(crate) physical_source: HashMap<Ulid, Vec<u32>>,
    pub(crate) physical_target: HashMap<Ulid, Vec<u32>>,

    // Volume syncs which we're waiting for a response from Pipewire
    pub(crate) pending_volume_syncs: HashMap<u32, u8>,

    // Maps node to a Meter
    pub(crate) meter_enabled: bool,
    pub(crate) meter_map: HashMap<Ulid, Ulid>,
    pub(crate) meter_callback: Sender<(Ulid, u8)>,

    meter_receiver: Option<mpsc::Receiver<(Ulid, u8)>>,
    meter_broadcast: broadcast::Sender<MeterEvent>,

    // Custom filter configs
    pub(crate) filter_config: HashMap<Ulid, FilterConfig>,

    // These two define which nodes should be considered the start / end points for
    // a route, this is so we can keep filter management isolated.
    pub(crate) source_filter_end: HashMap<Ulid, Ulid>,
    pub(crate) target_filter_start: HashMap<Ulid, Ulid>,

    // A list of physical nodes
    pub(crate) node_list: EnumMap<DeviceType, Vec<PhysicalDevice>>,
    pub(crate) device_nodes: HashMap<u32, DeviceNode>,

    // For incoming physical sources, these filters bridge them to the pipeweaver tree without
    // the devices themselves becoming attached, allowing them to maintain their own clocks.
    pub(crate) bridged_filters: HashMap<u32, (Ulid, Ulid)>,

    // A list of application nodes
    pub(crate) application_nodes: HashMap<u32, ApplicationNode>,
    pub(crate) application_target_ignore: HashMap<u32, Option<NodeTarget>>,
}

impl PipewireManager {
    pub fn new(config: PipewireManagerConfig) -> Self {
        let (meter_tx, meter_rx) = mpsc::channel(32);

        Self {
            command_receiver: config.command_receiver,
            worker_sender: config.worker_sender,
            ready_sender: config.ready_sender,

            pipewire: None,
            clock_rate: None,
            default_source: None,
            default_target: None,

            profile: config.profile,

            source_map: HashMap::default(),

            physical_source: HashMap::default(),
            physical_target: HashMap::default(),

            pending_volume_syncs: HashMap::default(),

            meter_enabled: false,
            meter_map: HashMap::default(),
            meter_callback: meter_tx,
            meter_receiver: Some(meter_rx),
            meter_broadcast: config.meter_sender,

            filter_config: Default::default(),
            source_filter_end: Default::default(),
            target_filter_start: Default::default(),

            node_list: Default::default(),
            device_nodes: Default::default(),
            bridged_filters: Default::default(),

            application_nodes: Default::default(),
            application_target_ignore: Default::default(),
        }
    }

    pub(crate) fn pipewire(&self) -> &PipewireRunner {
        if let Some(pipewire) = &self.pipewire {
            return pipewire;
        }
        panic!("Attempted to Get Pipewire before starting");
    }

    async fn get_audio_config(&self) -> AudioConfiguration {
        AudioConfiguration {
            profile: self.profile.clone(),
            filter_config: self.filter_config.clone(),
            devices: self.node_list.clone(),
            defaults: enum_map! {
                DeviceType::Source => match &self.default_source {
                    None => None,
                    Some(target) => match target {
                        NodeTarget::Node(id) => Some(AppTarget::Managed(*id)),
                        NodeTarget::UnmanagedNode(id) => Some(AppTarget::Unmanaged(*id)),
                    }
                },
                DeviceType::Target => match &self.default_target {
                    None => None,
                    Some(target) => match target {
                        NodeTarget::Node(id) => Some(AppTarget::Managed(*id)),
                        NodeTarget::UnmanagedNode(id) => Some(AppTarget::Unmanaged(*id)),
                    }
                },
            },
            defaults_id: enum_map! {
                DeviceType::Source => match &self.default_source {
                    None => None,
                    Some(target) => match target {
                        NodeTarget::Node(id) => Some(*id),
                        NodeTarget::UnmanagedNode(id) => self.find_ulid_for_pw_id(*id),
                    }
                },
                DeviceType::Target => match &self.default_target {
                    None => None,
                    Some(target) => match target {
                        NodeTarget::Node(id) => Some(*id),
                        NodeTarget::UnmanagedNode(id) => self.find_ulid_for_pw_id(*id),
                    }
                },
            },

            applications: {
                let mut sources: HashMap<String, HashMap<String, Vec<Application>>> =
                    HashMap::new();
                let mut targets: HashMap<String, HashMap<String, Vec<Application>>> =
                    HashMap::new();

                for (id, application) in &self.application_nodes {
                    let app_type = get_application_type(application.node_class);
                    let map = match app_type {
                        DeviceType::Source => &mut sources,
                        DeviceType::Target => &mut targets,
                    };

                    let app = Application {
                        node_id: *id,
                        name: application.name.clone(),

                        volume: application.volume,
                        muted: application.muted,
                        title: application.title.clone(),

                        target: match application.media_target {
                            None => None,
                            Some(None) => None,
                            Some(Some(target)) => match target {
                                NodeTarget::Node(id) => Some(AppTarget::Managed(id)),
                                NodeTarget::UnmanagedNode(id) => Some(AppTarget::Unmanaged(id)),
                            },
                        },
                        target_id: match application.media_target {
                            None => None,
                            Some(None) => None,
                            Some(Some(target)) => match target {
                                NodeTarget::Node(id) => Some(id),
                                NodeTarget::UnmanagedNode(id) => self.find_ulid_for_pw_id(id),
                            },
                        },
                    };

                    if let Some(process) = map.get_mut(&application.process_name) {
                        if let Some(title) = process.get_mut(&application.name) {
                            title.push(app);
                        } else {
                            process.insert(application.name.clone(), vec![app]);
                        }
                    } else {
                        map.insert(
                            application.process_name.clone(),
                            HashMap::from([(application.name.clone(), vec![app])]),
                        );
                    }
                }

                enum_map! {
                    DeviceType::Source => sources.clone(),
                    DeviceType::Target => targets.clone(),
                }
            },
        }
    }

    pub async fn run(&mut self) {
        debug!("[Pipewire Runner] Starting Event Loop");
        let (send, recv) = std::sync::mpsc::channel();
        let send_sync = send.clone();

        // We need a largish buffer here because it's impossible to know how much data pipewire is
        // going to throw at us at any given point in time, especially seeing as devices and volume
        // changes are going to flood in, especially on load.
        let (send_async, mut recv_async) = mpsc::channel(2048);
        let send_local_async = send_async.clone();

        // Side channel: the wrapper thread raises this the instant it sees `Exited`, independent
        // of whether the manager loop is currently free to read from `recv_async`. Any handler
        // which awaits the Pipewire thread is raced against this via `guard!` / `or_exit`.
        let (exit_tx, mut exit_rx) = watch::channel(false);

        // Spawn up the Sync -> Async task loop
        let receiver = thread::spawn(move || run_receiver_wrapper(recv, send_async, exit_tx));

        // Run up the Pipewire Handler
        let pipewire = PipewireRunner::new(send.clone());
        self.pipewire = match pipewire {
            Ok(pipewire) => Some(pipewire),
            Err(e) => {
                error!("Error Connecting to Pipewire: {}", e);

                // Stop the receiver wrapper
                let _ = send_sync.send(PipewireReceiver::Quit);
                let _ = receiver.join();

                return;
            }
        };

        // Hold until we receive a clock value
        let mut loaded_profile = false;

        // Wait 1 second to process volume inputs from Pipewire
        let mut initial_ready = false;
        let mut initial_ready_timer = Box::pin(sleep(Duration::from_secs(1)));

        // This is a simple timer for applications. Because they won't appear with their default
        // routes, it's best to give them half a second for pipewire to read the data and propagate
        // it. The Pipeweaver frontend will briefly wait before presenting it.
        let mut application_timers: HashMap<u32, JoinHandle<()>> = HashMap::new();
        let (application_ready_tx, mut application_ready_rx) = mpsc::channel(256);

        // A simple list of applications which have been discovered, but not flagged 'Ready'
        let mut discovered_applications: HashMap<u32, ApplicationNode> = HashMap::new();
        let mut requeue: Vec<PipewireReceiver> = vec![];

        // Pull out the Meter Receiver
        let mut meter_receiver = self.meter_receiver.take().unwrap();
        let mut meter_buffer: Vec<(Ulid, u8)> = Vec::with_capacity(64);

        let mut pipewire_exited = false;

        loop {
            select!(
                biased;
                Some(command) = self.command_receiver.recv() => {
                    match command {
                        ManagerMessage::Execute(command, tx) => {
                            match or_exit(&mut exit_rx, self.handle_command(command)).await {
                                Some(result) => {
                                    // Map the result to a PW Response and send it
                                    let _ = tx.send(match result {
                                        Ok(response) => response,
                                        Err(e) => PWCommandResponse::Err(e.to_string())
                                    });
                                }
                                None => {
                                    let _ = tx.send(PWCommandResponse::Err("Pipewire exited".to_string()));
                                    debug!("Pipewire exited while executing a command");
                                    pipewire_exited = true;
                                    break;
                                }
                            }
                        }
                        ManagerMessage::GetAudioConfiguration(tx) => {
                            let _ = tx.send(self.get_audio_config().await);
                        }
                        ManagerMessage::SetMetering(enabled) => {
                            let _ = guard!(&mut exit_rx, self.set_metering(enabled), pipewire_exited);
                        }
                        ManagerMessage::SetAudioQuantum(value, callback) => {
                            self.profile.audio_node_quantum = value;
                            let _ = callback.send(());
                        }
                        ManagerMessage::Quit => {
                            info!("[Manager] Stopping");
                            break;
                        }
                    }
                }
                Some(msg) = recv_async.recv() => {
                    if let PipewireReceiver::AnnouncedClock(clock) = msg {
                        if loaded_profile {
                            warn!("Clock Received after Profile Loaded");
                            continue;
                        }

                        if let Some(clock) = clock {
                            self.clock_rate = Some(clock);
                        } else {
                            self.clock_rate = Some(48000);
                        }

                        if !loaded_profile {
                            // Requeue all previous messages before loading the profile, this
                            // needs to be done here to prevent messages during loading from
                            // superseding what we've already received.
                            for msg in &requeue {
                                let _ = send_local_async.send(msg.clone()).await;
                            }

                            debug!("Loading Profile, Clock Rate: {:?}", self.clock_rate);
                            if let Err(e) = guard!(&mut exit_rx, self.load_profile(), pipewire_exited) {
                                error!("Error Loading Profile: {}", e);
                            }
                            loaded_profile = true;

                            // Let the primary worker know we're ready
                            let _ = self
                                .ready_sender
                                .take()
                                .expect("Ready Sender Missing")
                                .send(());

                            continue;
                        }
                    } else if !loaded_profile {
                        // Profile hasn't been loaded yet, queue this for after it has.
                        requeue.push(msg.clone());
                        continue;
                    }

                    match msg {
                        PipewireReceiver::Exited => {
                            // The pipewire connection has apparently gone, we need to stop
                            pipewire_exited = true;
                            break;
                        }

                        PipewireReceiver::AnnouncedClock(_) => {
                            warn!("This shouldn't happen twice!");
                        }

                        PipewireReceiver::DefaultChanged(class, target) => {
                            match class {
                                MediaClass::Source => {
                                    self.default_source = Some(target);
                                }
                                MediaClass::Sink => {
                                    self.default_target = Some(target);
                                }
                                _ => error!("Invalid MediaClass for Default")
                            }

                            debug!("Default {:?} Changed to {:?}", class, target);
                            let _ = self.worker_sender.send(TransientChange).await;
                        }

                        PipewireReceiver::DeviceAdded(node) => {
                            debug!("Device Found: {:?}, Type: {:?}", node.description, node.node_class);

                            // Create the 'Status' object
                            let physical_node = PhysicalDevice {
                                id: Ulid::generate(),

                                node_id: node.node_id,
                                name: node.name.clone(),
                                description: node.description.clone(),
                                is_usable: node.is_usable,
                                volume: node.volume,
                                muted: node.muted,

                                ports: enum_map!{
                                    PortDirection::In => node.ports[Direction::In].iter().map(|port| PhysicalDevicePort {
                                        name: port.name.clone(),
                                        channel: port.channel.clone(),
                                    }).collect(),
                                    PortDirection::Out => node.ports[Direction::Out].iter().map(|port| PhysicalDevicePort {
                                        name: port.name.clone(),
                                        channel: port.channel.clone(),
                                    }).collect(),
                                }
                            };

                            let (is_source, is_target) = match node.node_class {
                                MediaClass::Source => (true, false),
                                MediaClass::Sink => (false, true),
                                MediaClass::Duplex => (true, true),
                            };

                            if is_source {
                                self.node_list[DeviceType::Source].push(physical_node.clone());
                                if node.is_usable {
                                    let sender = self.worker_sender.clone();
                                    let _ = guard!(
                                        &mut exit_rx,
                                        self.source_device_added(physical_node.clone(), sender.clone()),
                                        pipewire_exited
                                    );
                                }
                            }
                            if is_target {
                                self.node_list[DeviceType::Target].push(physical_node.clone());
                                if node.is_usable {
                                    let sender = self.worker_sender.clone();
                                    let _ = guard!(
                                        &mut exit_rx,
                                        self.target_device_added(physical_node, sender),
                                        pipewire_exited
                                    );
                                }
                            }

                            // Add node to our definitive list
                            self.device_nodes.insert(node.node_id, node);
                            if self.worker_sender.capacity() > 0 {
                                let _ = self.worker_sender.send(TransientChange).await;
                            }
                        }
                        PipewireReceiver::DeviceVolumeChanged(id, volume) => {
                            if let Some(node) = self.device_nodes.get_mut(&id) {
                                node.volume = volume;
                            }

                            for device_type in DeviceType::iter() {
                                for device in self.node_list[device_type].iter_mut() {
                                    if device.node_id == id {
                                        device.volume = volume;
                                    }
                                }
                            }

                            let _ = guard!(&mut exit_rx, self.device_sync_volume(id, volume), pipewire_exited);
                            let _ = self.worker_sender.send(TransientChange).await;
                        }
                        PipewireReceiver::DeviceMuteChanged(id, muted) => {
                            if let Some(node) = self.device_nodes.get_mut(&id) {
                                node.muted = muted;
                            }

                            for device_type in DeviceType::iter() {
                                for device in self.node_list[device_type].iter_mut() {
                                    if device.node_id == id {
                                        device.muted = muted;
                                    }
                                }
                            }

                            let _ = guard!(&mut exit_rx, self.device_sync_mute(id, muted), pipewire_exited);
                            let _ = self.worker_sender.send(TransientChange).await;
                        }
                        PipewireReceiver::DeviceRemoved(id) => {
                            debug!("Device Removed: {}", id);
                            if let Some(node) = self.device_nodes.remove(&id) {
                                match node.node_class {
                                    MediaClass::Source => {
                                        let _ = guard!(&mut exit_rx, self.source_device_removed(id), pipewire_exited);
                                    }
                                    MediaClass::Sink => {
                                        let _ = guard!(&mut exit_rx, self.target_device_removed(id), pipewire_exited);
                                    }
                                    MediaClass::Duplex => {
                                        let _ = guard!(&mut exit_rx, self.source_device_removed(id), pipewire_exited);
                                        let _ = guard!(&mut exit_rx, self.target_device_removed(id), pipewire_exited);
                                    }
                                }
                                let _ = self.worker_sender.send(TransientChange).await;
                            }
                            if let Some((input, output)) = self.bridged_filters.remove(&id) {
                                // Physical node is gone, remove the bridge filters
                                let _ = guard!(&mut exit_rx, self.filter_remove(input), pipewire_exited);
                                let _ = guard!(&mut exit_rx, self.filter_remove(output), pipewire_exited);
                            }

                        }
                        PipewireReceiver::DeviceUsable(id, usable) => {
                            // TODO: I shouldn't need to call this anymore
                            // The usability of a device is known as soon as it arrives, and isn't
                            // updated during runtime anymore (I think?)

                            if let Some(dev) = self.device_nodes.get_mut(&id) {
                                if dev.is_usable == usable {
                                    continue;
                                }

                                debug!("Usability Changed for Node {}: {} -> {}", id, dev.is_usable, usable);
                                dev.is_usable = usable;

                                let node_class = dev.node_class;

                                // Create physical node for attachment
                                let physical_node = PhysicalDevice {
                                    id: Ulid::generate(),

                                    node_id: id,
                                    name: dev.name.clone(),
                                    description: dev.description.clone(),
                                    is_usable: usable,

                                    volume: dev.volume,
                                    muted: false,

                                    ports: enum_map!{
                                        PortDirection::In => dev.ports[Direction::In].iter().map(|port| PhysicalDevicePort {
                                            name: port.name.clone(),
                                            channel: port.channel.clone(),
                                        }).collect(),
                                        PortDirection::Out => dev.ports[Direction::Out].iter().map(|port| PhysicalDevicePort {
                                            name: port.name.clone(),
                                            channel: port.channel.clone(),
                                        }).collect(),
                                    }
                                };

                                // Update node_list
                                match node_class {
                                    MediaClass::Source => {
                                        if let Some(node) = self.node_list[DeviceType::Source]
                                            .iter_mut()
                                            .find(|n| n.node_id == id)
                                        {
                                            node.is_usable = usable;
                                        }
                                    }
                                    MediaClass::Sink => {
                                        if let Some(node) = self.node_list[DeviceType::Target]
                                            .iter_mut()
                                            .find(|n| n.node_id == id)
                                        {
                                            node.is_usable = usable;
                                        }
                                    }
                                    MediaClass::Duplex => {
                                        if let Some(node) = self.node_list[DeviceType::Source]
                                            .iter_mut()
                                            .find(|n| n.node_id == id)
                                        {
                                            node.is_usable = usable;
                                        }
                                        if let Some(node) = self.node_list[DeviceType::Target]
                                            .iter_mut()
                                            .find(|n| n.node_id == id)
                                        {
                                            node.is_usable = usable;
                                        }
                                    }
                                }

                                // Handle connection/disconnection based on usability
                                if usable {
                                    // Device became usable, connect it
                                    match node_class {
                                        MediaClass::Source => {
                                            let sender = self.worker_sender.clone();
                                            let _ = guard!(
                                                &mut exit_rx,
                                                self.source_device_added(physical_node, sender),
                                                pipewire_exited
                                            );
                                        }
                                        MediaClass::Sink => {
                                            let sender = self.worker_sender.clone();
                                            let _ = guard!(
                                                &mut exit_rx,
                                                self.target_device_added(physical_node, sender),
                                                pipewire_exited
                                            );
                                        }
                                        MediaClass::Duplex => {
                                            let sender = self.worker_sender.clone();
                                            let _ = guard!(
                                                &mut exit_rx,
                                                self.source_device_added(physical_node.clone(), sender.clone()),
                                                pipewire_exited
                                            );
                                            let _ = guard!(
                                                &mut exit_rx,
                                                self.target_device_added(physical_node, sender),
                                                pipewire_exited
                                            );
                                        }
                                    }
                                } else {
                                    // Device became unusable, disconnect it
                                    match node_class {
                                        MediaClass::Source => {
                                            let _ = guard!(&mut exit_rx, self.source_device_disconnect(id), pipewire_exited);
                                        }
                                        MediaClass::Sink => {
                                            let _ = guard!(&mut exit_rx, self.target_device_disconnect(id), pipewire_exited);
                                        }
                                        MediaClass::Duplex => {
                                            let _ = guard!(&mut exit_rx, self.source_device_disconnect(id), pipewire_exited);
                                            let _ = guard!(&mut exit_rx, self.target_device_disconnect(id), pipewire_exited);
                                        }
                                    }
                                }
                            }
                            let _ = self.worker_sender.send(TransientChange).await;
                        }
                        PipewireReceiver::ManagedLinkDropped(source, target) => {
                            warn!("Managed Link Removed: {:?} {:?}, reestablishing", source, target);

                            // This can happen and be flagged if pipewire has failed to create a link,
                            // often this is caused due to it being unable to create a buffer due to
                            // a huge volume of links being sent at once. Before sending the new
                            // request, we need to wait for a moment for pipewire to catch up,
                            // otherwise we may end up with dodgy links or other problems.
                            if or_exit(&mut exit_rx, sleep(Duration::from_millis(100))).await.is_none() {
                                debug!("Pipewire exited while waiting to reestablish link");
                                pipewire_exited = true;
                                break;
                            }

                            if let Err(e) = guard!(
                                &mut exit_rx,
                                self.link_create_type_to_type(source, target),
                                pipewire_exited
                            ) {
                                warn!("Unable to reestablish link: {}", e);
                            }
                        }
                        PipewireReceiver::ApplicationAdded(node) => {
                            if node.media_target.is_some() {
                                // We already have a target defined, no point waiting for it.
                                let _ = self.application_appeared(node);

                                if self.worker_sender.capacity() > 0 {
                                    let _ = self.worker_sender.send(TransientChange).await;
                                }
                                continue;
                            }

                            if application_timers.contains_key(&node.node_id) {
                                continue;
                            }

                            let done = application_ready_tx.clone();
                            let handle = tokio::spawn(async move {
                                sleep(Duration::from_millis(250)).await;
                                let _ = done.send(node.node_id).await;
                            });
                            application_timers.insert(node.node_id, handle);
                            discovered_applications.insert(node.node_id, node);
                        }
                        PipewireReceiver::ApplicationTargetChanged(id, target) => {
                            if let Some(handle) = application_timers.remove(&id) {
                                if let Some(mut node) = discovered_applications.remove(&id) {
                                    debug!("Route Received During Discovery: {}, {:?}", id, target);

                                    // Ok, set this target, and flag this application as appeared.
                                    node.media_target = Some(target);
                                    let _ = self.application_appeared(node);
                                }
                                handle.abort();
                            } else {
                                let _ = self.application_target_changed(id, Some(target));
                            }

                            if self.worker_sender.capacity() > 0 {
                                let _ = self.worker_sender.send(TransientChange).await;
                            }
                        }
                        PipewireReceiver::ApplicationVolumeChanged(id, volume) => {
                            // Are we still waiting for this application to finalise?
                            if let Some(application) = discovered_applications.get_mut(&id) {
                                debug!("Application Volume Changed during Discovery Phase: {}", volume);
                                application.volume = volume;
                            } else {
                                let _ = self.application_volume_changed(id, volume);
                                if self.worker_sender.capacity() > 0 {
                                    let _ = self.worker_sender.send(TransientChange).await;
                                }
                            }
                        }
                        PipewireReceiver::ApplicationTitleChanged(id, title) => {
                            if let Some(application) = discovered_applications.get_mut(&id) {
                                debug!("Application Title Changed during Discovery Phase: {}", title);
                                application.title = Some(title);
                            } else {
                                let _ = self.application_title_changed(id, title);
                                if self.worker_sender.capacity() > 0 {
                                    let _ = self.worker_sender.send(TransientChange).await;
                                }
                            }
                        }
                        PipewireReceiver::ApplicationMuteChanged(id, muted) => {
                            if let Some(application) = discovered_applications.get_mut(&id) {
                                debug!("Application Muted Changed during Discovery Phase: {}", muted);
                                application.muted = muted;
                            } else {
                                let _ = self.application_mute_changed(id, muted);
                                if self.worker_sender.capacity() > 0 {
                                    let _ = self.worker_sender.send(TransientChange).await;
                                }
                            }
                        }
                        PipewireReceiver::ApplicationRemoved(id) => {
                            // If this application disappears during the 'discovery' phase, clean it
                            if let Some(handle) = application_timers.remove(&id) {
                                debug!("Application Disappeared During Discovery Period: {}", id);
                                discovered_applications.remove(&id);
                                handle.abort();
                            } else {
                                let _ = self.application_removed(id);
                                if self.worker_sender.capacity() > 0 {
                                    let _ = self.worker_sender.send(TransientChange).await;
                                }
                            }
                        }
                        PipewireReceiver::NodeVolumeChanged(id, volume) => {
                            if initial_ready {
                                if let Err(e) = guard!(&mut exit_rx, self.sync_node_volume(id, volume), pipewire_exited) {
                                    warn!("Error Setting Volume: {}", e);
                                }
                                if self.worker_sender.capacity() > 0 {
                                    let _ = self.worker_sender.send(WorkerMessage::ProfileChanged).await;
                                }
                            }
                        }
                        PipewireReceiver::NodeMuteChanged(id, muted) => {
                            if let Err(e) = guard!(&mut exit_rx, self.sync_node_mute(id, muted), pipewire_exited) {
                                warn!("Error Setting Mute State: {}", e);
                            }

                            // Save the change in the profile
                            if self.worker_sender.capacity() > 0 {
                                let _ = self.worker_sender.send(WorkerMessage::ProfileChanged).await;
                            }
                        }
                        PipewireReceiver::Quit => {
                            // Note: the receiver wrapper consumes Quit and never forwards it, so
                            // this arm shouldn't be reachable in practice.
                            break;
                        }
                    }
                }
                _ = Pin::as_mut(&mut initial_ready_timer), if !initial_ready => {
                    debug!("Activating Pipewire Volume Manager");
                    guard!(&mut exit_rx, self.sync_all_pipewire_volumes(), pipewire_exited);
                    guard!(&mut exit_rx, self.sync_all_pipewire_mutes(), pipewire_exited);
                    initial_ready = true;
                }
                Some(node_id) = application_ready_rx.recv() => {
                    // An Application has been hanging around for 200ms without receiving a route,
                    // proceed assuming it's using a default.
                    application_timers.remove(&node_id);
                    if let Some(node) = discovered_applications.remove(&node_id) {
                        debug!("Node Arrived without Route, {}", node_id);
                        let _ = self.application_appeared(node);

                        if self.worker_sender.capacity() > 0 {
                            let _ = self.worker_sender.send(TransientChange).await;
                        }
                    }
                }
                result = meter_receiver.recv_many(&mut meter_buffer, 64) => {
                    if result > 0 {
                        for (id, percent) in meter_buffer.drain(..result) {
                            let _ = self.meter_broadcast.send(MeterEvent {
                                id,
                                percent
                            });
                        }
                    }
                }
            );
        }
        info!("[Manager] Stopping Pipewire");
        let _ = self
            .pipewire()
            .send_message(PipewireMessage::Quit(!pipewire_exited));
        let runtime = self.pipewire.take();
        drop(runtime);

        info!("[Manager] Stopping Message Wrapper");

        // Close the async side first
        recv_async.close();

        let _ = send_sync.send(PipewireReceiver::Quit);
        let _ = receiver.join();

        let _ = self.worker_sender.send(ManagerStopped).await;

        info!("[Manager] Stopped");
    }
}

// Kinda ugly, but we're going to wrap around a blocking receiver, and bounce messages to an async
pub fn run_receiver_wrapper(
    recv: StdRecv,
    resend: Sender<PipewireReceiver>,
    exit_tx: watch::Sender<bool>,
) {
    info!("[MessageWrapper] Starting Receive Wrapper");
    while let Ok(msg) = recv.recv() {
        if msg == PipewireReceiver::Quit {
            info!("[MessageWrapper] Stopping");
            // Received Quit message, break out.
            break;
        }
        if msg == PipewireReceiver::Exited {
            // Raise the flag *before* forwarding: if the async channel is full, blocking_send
            // could otherwise stall behind a stuck manager and the flag would never be set.
            debug!("[MessageWrapper] Pipewire Exited, raising exit flag");
            exit_tx.send_replace(true);
        }
        let _ = resend.blocking_send(msg);
    }
    info!("[MessageWrapper] Stopped");
}

pub async fn run_pipewire_manager(config: PipewireManagerConfig, stopped: oneshot::Sender<()>) {
    let mut manager = PipewireManager::new(config);
    manager.run().await;

    drop(manager);
    let _ = stopped.send(());
}

pub(crate) struct PipewireManagerConfig {
    pub(crate) profile: Profile,

    pub(crate) command_receiver: mpsc::Receiver<ManagerMessage>,
    pub(crate) worker_sender: Sender<WorkerMessage>,

    pub(crate) meter_sender: broadcast::Sender<MeterEvent>,

    pub(crate) ready_sender: Option<oneshot::Sender<()>>,
}

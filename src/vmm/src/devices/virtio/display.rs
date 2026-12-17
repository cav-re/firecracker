// Copyright 2026 Pixec
// SPDX-License-Identifier: Apache-2.0

//! Burrow's display: a virtio-gpu 2D device with one scanout and virtio-input
//! keyboard and tablet devices, all three backed by the `burrow-display`
//! crate. The queues are served on the VMM thread; frames leave and input
//! arrives on a Unix socket served by a thread of its own.

use std::fmt;
use std::io;
use std::ops::Deref;
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};

use burrow_display::gpu::{self, Gpu as GpuModel, GpuState};
use burrow_display::input::{self, Input as InputModel, InputState, Kind};
use burrow_display::server::{Display, Hooks};
use event_manager::{EventOps, Events, MutEventSubscriber};
use serde::{Deserialize, Serialize};
use vm_memory::{Bytes, GuestAddress};
use vmm_sys_util::epoll::EventSet;
use vmm_sys_util::eventfd::EventFd;

use crate::devices::virtio::ActivateError;
use crate::devices::virtio::device::{ActiveState, DeviceState, VirtioDevice, VirtioDeviceType};
use crate::devices::virtio::generated::virtio_config::VIRTIO_F_VERSION_1;
use crate::devices::virtio::persist::{PersistError, VirtioDeviceState};
use crate::devices::virtio::queue::{FIRECRACKER_MAX_QUEUE_SIZE, Queue};
use crate::devices::virtio::transport::{VirtioInterrupt, VirtioInterruptType};
use crate::impl_device_type;
use crate::logger::error;
use crate::vmm_config::display::DisplayConfig;
use crate::vstate::memory::GuestMemoryMmap;

pub const GPU_DEV_ID: &str = "gpu";
pub const KEYBOARD_DEV_ID: &str = "keyboard";
pub const TABLET_DEV_ID: &str = "tablet";

const NUM_QUEUES: usize = 2;

#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum DisplayError {
    /// Display socket: {0}
    Io(#[from] io::Error),
    /// Display state: {0}
    State(String),
    /// Virtio state: {0}
    VirtioState(#[from] PersistError),
}

struct Memory<'a>(&'a GuestMemoryMmap);

impl burrow_display::GuestMemory for Memory<'_> {
    fn read(&self, addr: u64, buf: &mut [u8]) -> Result<(), burrow_display::MemoryError> {
        self.0
            .read_slice(buf, GuestAddress(addr))
            .map_err(|_| burrow_display::MemoryError)
    }
}

/// What a snapshot keeps of one of the display's devices.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DisplayDeviceState {
    Gpu {
        virtio_state: VirtioDeviceState,
        config: DisplayConfig,
        gpu: GpuState,
    },
    Input {
        virtio_state: VirtioDeviceState,
        input: InputState,
    },
}

impl DisplayDeviceState {
    pub fn is_activated(&self) -> bool {
        match self {
            Self::Gpu { virtio_state, .. } | Self::Input { virtio_state, .. } => {
                virtio_state.activated
            }
        }
    }
}

/// A restored display's configuration and devices.
pub type Restored = (DisplayConfig, Vec<Arc<Mutex<dyn VirtioDevice>>>);

/// Restores a display from its snapshot entries, `(device id, state)`,
/// returning its configuration and the devices in the order given.
pub fn restore_display(
    mem: &GuestMemoryMmap,
    entries: &[(&str, &DisplayDeviceState)],
) -> Result<Restored, DisplayError> {
    let states: Vec<_> = entries.iter().map(|(_, state)| *state).collect();
    let DisplayDevices {
        gpu,
        keyboard,
        tablet,
    } = DisplayDevices::restore(mem, &states)?;
    let config = gpu.config().clone();
    let mut devices: Vec<(&str, Arc<Mutex<dyn VirtioDevice>>)> = vec![
        (GPU_DEV_ID, Arc::new(Mutex::new(gpu))),
        (KEYBOARD_DEV_ID, Arc::new(Mutex::new(keyboard))),
        (TABLET_DEV_ID, Arc::new(Mutex::new(tablet))),
    ];
    let ordered = entries
        .iter()
        .map(|(id, _)| {
            let at = devices
                .iter()
                .position(|(have, _)| have == id)
                .ok_or_else(|| DisplayError::State(format!("no display device is named {id}")))?;
            Ok(devices.swap_remove(at).1)
        })
        .collect::<Result<_, DisplayError>>()?;
    Ok((config, ordered))
}

/// The three devices of one display, sharing its socket.
#[derive(Debug)]
pub struct DisplayDevices {
    pub gpu: Gpu,
    pub keyboard: Input,
    pub tablet: Input,
}

impl DisplayDevices {
    pub fn new(config: &DisplayConfig) -> Result<Self, DisplayError> {
        Self::build(
            config,
            GpuModel::new(config.width, config.height),
            [
                InputModel::new(Kind::Keyboard),
                InputModel::new(Kind::Tablet),
            ],
            None,
        )
    }

    /// The devices as a snapshot left them: one GPU and two inputs.
    pub fn restore(
        mem: &GuestMemoryMmap,
        states: &[&DisplayDeviceState],
    ) -> Result<Self, DisplayError> {
        let invalid = |e: gpu::StateError| DisplayError::State(e.to_string());
        let mut gpu = None;
        let mut inputs = Vec::new();
        for state in states {
            match state {
                DisplayDeviceState::Gpu {
                    virtio_state,
                    config,
                    gpu: model,
                } => gpu = Some((virtio_state, config, model)),
                DisplayDeviceState::Input {
                    virtio_state,
                    input,
                } => inputs.push((virtio_state, input)),
            }
        }
        let (Some((gpu_virtio, config, model)), [first, second]) = (gpu, inputs.as_slice()) else {
            return Err(DisplayError::State(
                "a display needs one GPU and two input devices".into(),
            ));
        };
        let first_model = InputModel::restore(*first.1).map_err(invalid)?;
        let second_model = InputModel::restore(*second.1).map_err(invalid)?;
        let ((keyboard, keyboard_virtio), (tablet, tablet_virtio)) = match first_model.kind() {
            Kind::Keyboard => ((first_model, first.0), (second_model, second.0)),
            Kind::Tablet => ((second_model, second.0), (first_model, first.0)),
        };
        let queues = |state: &VirtioDeviceState, kind| {
            state.build_queues_checked(mem, kind, NUM_QUEUES, FIRECRACKER_MAX_QUEUE_SIZE)
        };
        let mut devices = Self::build(
            config,
            GpuModel::restore(model.clone()).map_err(invalid)?,
            [keyboard, tablet],
            Some([
                queues(gpu_virtio, VirtioDeviceType::Gpu)?,
                queues(keyboard_virtio, VirtioDeviceType::Input)?,
                queues(tablet_virtio, VirtioDeviceType::Input)?,
            ]),
        )?;
        for (common, state) in [
            (&mut devices.gpu.common, gpu_virtio),
            (&mut devices.keyboard.common, keyboard_virtio),
            (&mut devices.tablet.common, tablet_virtio),
        ] {
            common.avail_features = state.avail_features;
            common.acked_features = state.acked_features;
        }
        Ok(devices)
    }

    fn build(
        config: &DisplayConfig,
        gpu: GpuModel<burrow_display::server::Memfd>,
        inputs: [InputModel; 2],
        queues: Option<[Vec<Queue>; 3]>,
    ) -> Result<Self, DisplayError> {
        let [gpu_queues, keyboard_queues, tablet_queues] =
            queues.unwrap_or_else(|| std::array::from_fn(|_| fresh_queues()));
        let host_evts = [
            EventFd::new(libc::EFD_NONBLOCK)?,
            EventFd::new(libc::EFD_NONBLOCK)?,
            EventFd::new(libc::EFD_NONBLOCK)?,
        ];
        let wake = |evt: &EventFd| -> io::Result<Box<dyn Fn() + Send + Sync>> {
            let evt = evt.try_clone()?;
            Ok(Box::new(move || {
                let _ = evt.write(1);
            }))
        };
        let hooks = Hooks {
            gpu: wake(&host_evts[0])?,
            input: [wake(&host_evts[1])?, wake(&host_evts[2])?],
        };
        let display = Arc::new(Display::new(gpu, inputs, hooks)?);

        match std::fs::remove_file(&config.socket) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let listener = UnixListener::bind(&config.socket)?;

        let [gpu_evt, keyboard_evt, tablet_evt] = host_evts;
        Ok(Self {
            gpu: Gpu {
                common: Common::new(
                    (1 << VIRTIO_F_VERSION_1) | (1 << gpu::F_EDID),
                    gpu_queues,
                    gpu_evt,
                    Arc::clone(&display),
                )?,
                config: config.clone(),
                listener: Some(listener),
            },
            keyboard: Input {
                common: Common::new(
                    1 << VIRTIO_F_VERSION_1,
                    keyboard_queues,
                    keyboard_evt,
                    Arc::clone(&display),
                )?,
                kind: Kind::Keyboard,
            },
            tablet: Input {
                common: Common::new(1 << VIRTIO_F_VERSION_1, tablet_queues, tablet_evt, display)?,
                kind: Kind::Tablet,
            },
        })
    }
}

fn fresh_queues() -> Vec<Queue> {
    vec![Queue::new(FIRECRACKER_MAX_QUEUE_SIZE); NUM_QUEUES]
}

/// What the GPU and input devices hold alike.
struct Common {
    avail_features: u64,
    acked_features: u64,
    activate_evt: EventFd,
    host_evt: EventFd,
    device_state: DeviceState,
    queues: Vec<Queue>,
    queue_evts: Vec<EventFd>,
    display: Arc<Display>,
}

impl fmt::Debug for Common {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Common")
            .field("avail_features", &self.avail_features)
            .field("acked_features", &self.acked_features)
            .field("activated", &self.device_state.is_activated())
            .finish()
    }
}

impl Common {
    fn new(
        features: u64,
        queues: Vec<Queue>,
        host_evt: EventFd,
        display: Arc<Display>,
    ) -> io::Result<Self> {
        Ok(Self {
            avail_features: features,
            acked_features: 0,
            activate_evt: EventFd::new(libc::EFD_NONBLOCK)?,
            host_evt,
            device_state: DeviceState::Inactive,
            queue_evts: (0..NUM_QUEUES)
                .map(|_| EventFd::new(libc::EFD_NONBLOCK))
                .collect::<io::Result<_>>()?,
            queues,
            display,
        })
    }

    fn mem(&self) -> Option<&GuestMemoryMmap> {
        self.device_state.active_state().map(|s| &s.mem)
    }

    fn signal(&self, kind: VirtioInterruptType) {
        if let Some(state) = self.device_state.active_state()
            && let Err(e) = state.interrupt.trigger(kind)
        {
            error!("display: failed to signal the guest: {e:?}");
        }
    }

    fn activate(
        &mut self,
        mem: GuestMemoryMmap,
        interrupt: Arc<dyn VirtioInterrupt>,
    ) -> Result<(), ActivateError> {
        for queue in self.queues.iter_mut() {
            queue
                .initialize(&mem)
                .map_err(ActivateError::QueueMemoryError)?;
        }
        self.activate_evt
            .write(1)
            .map_err(|_| ActivateError::EventFd)?;
        self.device_state = DeviceState::Activated(ActiveState { mem, interrupt });
        Ok(())
    }

    fn register(&self, ops: &mut EventOps) {
        let events = [
            (&self.queue_evts[0], QUEUE_0),
            (&self.queue_evts[1], QUEUE_1),
            (&self.host_evt, HOST),
        ];
        for (fd, data) in events {
            if let Err(e) = ops.add(Events::with_data(fd, data, EventSet::IN)) {
                error!("display: failed to register an event: {e}");
            }
        }
    }

    fn init(&self, ops: &mut EventOps) {
        if self.device_state.is_activated() {
            self.register(ops);
        } else if let Err(e) = ops.add(Events::with_data(
            &self.activate_evt,
            ACTIVATE,
            EventSet::IN,
        )) {
            error!("display: failed to register the activate event: {e}");
        }
    }

    /// Takes the event, returning which one it was once the device is
    /// running.
    fn event(&mut self, events: Events, ops: &mut EventOps) -> Option<u32> {
        let source = events.data();
        let fd = match source {
            ACTIVATE => &self.activate_evt,
            QUEUE_0 => &self.queue_evts[0],
            QUEUE_1 => &self.queue_evts[1],
            HOST => &self.host_evt,
            _ => return None,
        };
        let _ = fd.read();
        if !self.device_state.is_activated() {
            return None;
        }
        if source == ACTIVATE {
            self.register(ops);
            let _ = ops.remove(Events::with_data(
                &self.activate_evt,
                ACTIVATE,
                EventSet::IN,
            ));
            return Some(HOST);
        }
        Some(source)
    }
}

const ACTIVATE: u32 = 0;
const QUEUE_0: u32 = 1;
const QUEUE_1: u32 = 2;
const HOST: u32 = 3;

macro_rules! impl_virtio_common {
    () => {
        fn id(&self) -> &str {
            self.dev_id()
        }

        fn queues(&self) -> &[Queue] {
            &self.common.queues
        }

        fn queues_mut(&mut self) -> &mut [Queue] {
            &mut self.common.queues
        }

        fn queue_events(&self) -> &[EventFd] {
            &self.common.queue_evts
        }

        fn interrupt_trigger(&self) -> &dyn VirtioInterrupt {
            self.common
                .device_state
                .active_state()
                .expect("Device is not initialized")
                .interrupt
                .deref()
        }

        fn avail_features(&self) -> u64 {
            self.common.avail_features
        }

        fn acked_features(&self) -> u64 {
            self.common.acked_features
        }

        fn set_acked_features(&mut self, acked_features: u64) {
            self.common.acked_features = acked_features;
        }

        fn is_activated(&self) -> bool {
            self.common.device_state.is_activated()
        }
    };
}

#[derive(Debug)]
pub struct Gpu {
    common: Common,
    config: DisplayConfig,
    listener: Option<UnixListener>,
}

impl Gpu {
    fn dev_id(&self) -> &str {
        GPU_DEV_ID
    }

    pub fn config(&self) -> &DisplayConfig {
        &self.config
    }

    /// Starts serving the display socket on a thread confined by `filter`.
    pub fn serve(&mut self, filter: Arc<crate::seccomp::BpfProgram>) -> io::Result<()> {
        let Some(listener) = self.listener.take() else {
            return Ok(());
        };
        let display = Arc::clone(&self.common.display);
        std::thread::Builder::new()
            .name("fc_display".into())
            .spawn(move || {
                if let Err(e) = crate::seccomp::apply_filter(&filter) {
                    error!("display: failed to apply the seccomp filter: {e}");
                    return;
                }
                if let Err(e) = display.serve(&listener) {
                    error!("display: the socket failed: {e}");
                }
            })?;
        Ok(())
    }

    pub fn save(&self) -> DisplayDeviceState {
        DisplayDeviceState::Gpu {
            virtio_state: VirtioDeviceState::from_device(self),
            config: self.config.clone(),
            gpu: self.common.display.gpu.lock().unwrap().state(),
        }
    }

    fn process_control(&mut self) {
        let Some(mem) = self.common.mem().cloned() else {
            return;
        };
        let mut used = false;
        {
            let mut gpu = self.common.display.gpu.lock().unwrap();
            loop {
                let head = match self.common.queues[0].pop() {
                    Ok(Some(head)) => head,
                    Ok(None) => break,
                    Err(e) => {
                        error!("display: {e}");
                        break;
                    }
                };
                let index = head.index;
                let mut request = Vec::new();
                let mut writable = Vec::new();
                for desc in head {
                    if desc.is_write_only() {
                        writable.push(desc);
                        continue;
                    }
                    let len = desc.len as usize;
                    if request.len() + len > gpu::MAX_REQUEST {
                        continue;
                    }
                    let start = request.len();
                    request.resize(start + len, 0);
                    if mem.read_slice(&mut request[start..], desc.addr).is_err() {
                        request.truncate(start);
                    }
                }
                let mut response = Vec::new();
                gpu.process(&Memory(&mem), &request, &mut response);
                let mut written = 0;
                for desc in writable {
                    if written == response.len() {
                        break;
                    }
                    let n = (desc.len as usize).min(response.len() - written);
                    if mem
                        .write_slice(&response[written..written + n], desc.addr)
                        .is_err()
                    {
                        break;
                    }
                    written += n;
                }
                if let Err(e) =
                    self.common.queues[0].add_used(index, u32::try_from(written).unwrap_or(0))
                {
                    error!("display: {e}");
                    break;
                }
                used = true;
            }
            if gpu.has_notices() {
                self.common.display.notify();
            }
        }
        self.common.queues[0].advance_used_ring_idx();
        if used {
            self.common.signal(VirtioInterruptType::Queue(0));
        }
    }

    fn process_cursor(&mut self) {
        let Some(mem) = self.common.mem().cloned() else {
            return;
        };
        let mut used = false;
        {
            let mut gpu = self.common.display.gpu.lock().unwrap();
            loop {
                let head = match self.common.queues[1].pop() {
                    Ok(Some(head)) => head,
                    Ok(None) => break,
                    Err(e) => {
                        error!("display: {e}");
                        break;
                    }
                };
                let index = head.index;
                if let Some(desc) = head.into_iter().find(|d| !d.is_write_only()) {
                    let mut request = vec![0u8; (desc.len as usize).min(64)];
                    if mem.read_slice(&mut request, desc.addr).is_ok() {
                        gpu.process_cursor(&Memory(&mem), &request);
                    }
                }
                if let Err(e) = self.common.queues[1].add_used(index, 0) {
                    error!("display: {e}");
                    break;
                }
                used = true;
            }
            if gpu.has_notices() {
                self.common.display.notify();
            }
        }
        self.common.queues[1].advance_used_ring_idx();
        if used {
            self.common.signal(VirtioInterruptType::Queue(1));
        }
    }

    fn service(&mut self) {
        let Some(mem) = self.common.mem() else {
            return;
        };
        let mut gpu = self.common.display.gpu.lock().unwrap();
        let config_changed = gpu.service(&Memory(mem));
        if gpu.has_notices() {
            self.common.display.notify();
        }
        drop(gpu);
        if config_changed {
            self.common.signal(VirtioInterruptType::Config);
        }
    }
}

impl VirtioDevice for Gpu {
    impl_device_type!(VirtioDeviceType::Gpu);
    impl_virtio_common!();

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        self.common
            .display
            .gpu
            .lock()
            .unwrap()
            .read_config(offset, data);
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        self.common
            .display
            .gpu
            .lock()
            .unwrap()
            .write_config(offset, data);
    }

    fn activate(
        &mut self,
        mem: GuestMemoryMmap,
        interrupt: Arc<dyn VirtioInterrupt>,
    ) -> Result<(), ActivateError> {
        self.common.activate(mem, interrupt)?;
        self.common.display.set_gpu_active(true);
        Ok(())
    }
}

impl MutEventSubscriber for Gpu {
    fn init(&mut self, ops: &mut EventOps) {
        self.common.init(ops);
        if self.common.device_state.is_activated() {
            // A subscription or resize that came before the restore finished.
            let _ = self.common.host_evt.write(1);
        }
    }

    fn process(&mut self, events: Events, ops: &mut EventOps) {
        match self.common.event(events, ops) {
            Some(QUEUE_0) => self.process_control(),
            Some(QUEUE_1) => self.process_cursor(),
            Some(HOST) => self.service(),
            _ => {}
        }
    }
}

#[derive(Debug)]
pub struct Input {
    common: Common,
    kind: Kind,
}

impl Input {
    fn dev_id(&self) -> &str {
        match self.kind {
            Kind::Keyboard => KEYBOARD_DEV_ID,
            Kind::Tablet => TABLET_DEV_ID,
        }
    }

    pub fn save(&self) -> DisplayDeviceState {
        DisplayDeviceState::Input {
            virtio_state: VirtioDeviceState::from_device(self),
            input: self.common.display.inputs[self.kind.index()]
                .lock()
                .unwrap()
                .state(),
        }
    }

    /// Moves queued host events into the buffers the guest has posted.
    fn deliver(&mut self) {
        let Some(mem) = self.common.mem().cloned() else {
            return;
        };
        let mut used = false;
        {
            let mut input = self.common.display.inputs[self.kind.index()]
                .lock()
                .unwrap();
            while let Some(event) = input.peek() {
                let head = match self.common.queues[0].pop() {
                    Ok(Some(head)) => head,
                    Ok(None) => break,
                    Err(e) => {
                        error!("display: {e}");
                        break;
                    }
                };
                let index = head.index;
                let mut written = 0;
                if let Some(desc) = head
                    .into_iter()
                    .find(|d| d.is_write_only() && d.len as usize >= input::EVENT_SIZE)
                    && mem.write_slice(&event.to_bytes(), desc.addr).is_ok()
                {
                    written = u32::try_from(input::EVENT_SIZE).unwrap_or(0);
                }
                if let Err(e) = self.common.queues[0].add_used(index, written) {
                    error!("display: {e}");
                    break;
                }
                input.pop();
                used = true;
            }
        }
        self.common.queues[0].advance_used_ring_idx();
        if used {
            self.common.signal(VirtioInterruptType::Queue(0));
        }
    }

    /// LED state from the guest, which nothing shows.
    fn drain_status(&mut self) {
        let mut used = false;
        loop {
            match self.common.queues[1].pop() {
                Ok(Some(head)) => {
                    if self.common.queues[1].add_used(head.index, 0).is_err() {
                        break;
                    }
                    used = true;
                }
                Ok(None) => break,
                Err(e) => {
                    error!("display: {e}");
                    break;
                }
            }
        }
        self.common.queues[1].advance_used_ring_idx();
        if used {
            self.common.signal(VirtioInterruptType::Queue(1));
        }
    }
}

impl VirtioDevice for Input {
    impl_device_type!(VirtioDeviceType::Input);
    impl_virtio_common!();

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        self.common.display.inputs[self.kind.index()]
            .lock()
            .unwrap()
            .read_config(offset, data);
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        self.common.display.inputs[self.kind.index()]
            .lock()
            .unwrap()
            .write_config(offset, data);
    }

    fn activate(
        &mut self,
        mem: GuestMemoryMmap,
        interrupt: Arc<dyn VirtioInterrupt>,
    ) -> Result<(), ActivateError> {
        self.common.activate(mem, interrupt)
    }

    fn prepare_save(&mut self) {
        self.common.display.inputs[self.kind.index()]
            .lock()
            .unwrap()
            .clear_pending();
    }
}

impl MutEventSubscriber for Input {
    fn init(&mut self, ops: &mut EventOps) {
        self.common.init(ops);
    }

    fn process(&mut self, events: Events, ops: &mut EventOps) {
        match self.common.event(events, ops) {
            Some(QUEUE_0) | Some(HOST) => self.deliver(),
            Some(QUEUE_1) => self.drain_status(),
            _ => {}
        }
    }
}

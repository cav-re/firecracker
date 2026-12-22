// Copyright 2026 Pixec. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A thread per request queue for drives on the io_uring engine, so that one queue's submissions
//! and completions do not wait behind another's on the VMM thread. Each thread has its own ring
//! over the image's files and runs under the VMM thread's seccomp filter.

use std::os::fd::AsRawFd;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use vmm_sys_util::eventfd::EventFd;

use super::device::DiskProperties;
use super::io::FileEngine;
use super::lane::{Lane, complete};
use super::metrics::BlockDeviceMetrics;
use crate::devices::virtio::queue::Queue;
use crate::devices::virtio::transport::VirtioInterrupt;
use crate::logger::{IncMetric, error};
use crate::rate_limiter::RateLimiter;
use crate::seccomp::BpfProgram;
use crate::vstate::memory::GuestMemoryMmap;

/// What a thread needs to serve one queue.
#[derive(Debug)]
pub struct Job {
    pub queue: Queue,
    pub queue_idx: u16,
    pub queue_evt: EventFd,
    /// The image, with a ring of the thread's own.
    pub disk: DiskProperties,
    pub mem: GuestMemoryMmap,
    pub interrupt: Arc<dyn VirtioInterrupt>,
    pub rate_limiter: Arc<Mutex<RateLimiter>>,
    pub metrics: Arc<BlockDeviceMetrics>,
    /// How long to keep polling the queue after the device returned requests to the guest.
    pub poll: Duration,
}

#[derive(Debug)]
enum Command {
    Start(Box<Job>),
    /// Take requests again: the rate limiter refilled.
    Kick,
    /// Finish the requests in flight and hand the queue back.
    Stop,
}

/// One queue's thread.
#[derive(Debug)]
pub struct Worker {
    commands: Option<Sender<Command>>,
    wake: Arc<EventFd>,
    stopped: Receiver<Queue>,
    running: bool,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// Starts an idle thread confined by `filter`.
    pub fn spawn(name: String, filter: Arc<BpfProgram>) -> std::io::Result<Worker> {
        let (commands, receiver) = channel();
        let (stopped_tx, stopped) = channel();
        let wake = Arc::new(EventFd::new(libc::EFD_NONBLOCK)?);
        let epoll = Epoll::new()?;
        let thread_wake = wake.clone();
        let thread = std::thread::Builder::new().name(name).spawn(move || {
            if let Err(err) = crate::seccomp::apply_filter(&filter) {
                error!("block: failed to apply the seccomp filter: {err}");
                return;
            }
            Thread {
                commands: receiver,
                wake: thread_wake,
                stopped: stopped_tx,
                epoll,
            }
            .run();
        })?;
        Ok(Worker {
            commands: Some(commands),
            wake,
            stopped,
            running: false,
            thread: Some(thread),
        })
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn start(&mut self, job: Job) {
        self.send(Command::Start(Box::new(job)));
        self.running = true;
    }

    /// Makes a running thread take requests again.
    pub fn kick(&self) {
        if self.running {
            self.send(Command::Kick);
        }
    }

    /// Waits for the thread to finish its requests and returns its queue.
    pub fn stop(&mut self) -> Option<Queue> {
        if !self.running {
            return None;
        }
        self.running = false;
        self.send(Command::Stop);
        self.stopped.recv().ok()
    }

    fn send(&self, command: Command) {
        if let Some(commands) = &self.commands
            && commands.send(command).is_ok()
        {
            let _ = self.wake.write(1);
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
        // The thread ends when it finds its command channel closed.
        self.commands = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Thread {
    commands: Receiver<Command>,
    wake: Arc<EventFd>,
    stopped: Sender<Queue>,
    epoll: Epoll,
}

const WAKE: u64 = 0;
const QUEUE: u64 = 1;
const COMPLETION: u64 = 2;

impl Thread {
    fn run(self) {
        loop {
            match self.commands.recv() {
                Ok(Command::Start(job)) => match self.serve(*job) {
                    Some(queue) => {
                        let _ = self.stopped.send(queue);
                    }
                    None => return,
                },
                Ok(Command::Kick) => {}
                Ok(Command::Stop) | Err(_) => return,
            }
        }
    }

    fn watch(&self, fd: i32, data: u64) {
        if let Err(err) = self.epoll.ctl(
            ControlOperation::Add,
            fd,
            EpollEvent::new(EventSet::IN, data),
        ) {
            error!("block: failed to watch an event: {err}");
        }
    }

    fn unwatch(&self, fd: i32) {
        let _ = self
            .epoll
            .ctl(ControlOperation::Delete, fd, EpollEvent::default());
    }

    /// Serves the job's queue until told to stop, and returns it; `None` if the device is gone.
    fn serve(&self, mut job: Job) -> Option<Queue> {
        let FileEngine::Async(engine) = &job.disk.file_engine else {
            error!("block: a queue thread needs the io_uring engine");
            return Some(job.queue);
        };
        let completion_fd = engine.completion_evt().as_raw_fd();
        self.watch(self.wake.as_raw_fd(), WAKE);
        self.watch(job.queue_evt.as_raw_fd(), QUEUE);
        self.watch(completion_fd, COMPLETION);

        let mut state = State {
            in_flight: 0,
            io_throttled: false,
        };
        let mut events = [EpollEvent::default(); 3];
        state.take(&mut job, false);
        let gone = 'serve: loop {
            let n = match self.epoll.wait(-1, &mut events) {
                Ok(n) => n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    error!("block: queue thread wait failed: {err}");
                    break false;
                }
            };
            let mut completed = false;
            for event in &events[..n] {
                match event.data() {
                    QUEUE => {
                        job.metrics.queue_event_count.inc();
                        let _ = job.queue_evt.read();
                        state.take(&mut job, false);
                    }
                    COMPLETION => {
                        if let FileEngine::Async(engine) = &job.disk.file_engine {
                            let _ = engine.completion_evt().read();
                        }
                        let hold = !job.poll.is_zero();
                        completed |= state.complete(&mut job, hold);
                    }
                    WAKE => {
                        let _ = self.wake.read();
                        loop {
                            match self.commands.try_recv() {
                                Ok(Command::Kick) => {
                                    state.take(&mut job, false);
                                }
                                Ok(Command::Stop) => break 'serve false,
                                Ok(Command::Start(_)) => {
                                    error!("block: queue thread already serving")
                                }
                                Err(TryRecvError::Empty) => break,
                                Err(TryRecvError::Disconnected) => break 'serve true,
                            }
                        }
                    }
                    _ => {}
                }
            }
            if completed && !job.poll.is_zero() {
                state.poll(&mut job);
            }
        };

        state.drain(&mut job);
        self.unwatch(completion_fd);
        self.unwatch(job.queue_evt.as_raw_fd());
        self.unwatch(self.wake.as_raw_fd());
        (!gone).then_some(job.queue)
    }
}

struct State {
    in_flight: u32,
    io_throttled: bool,
}

impl State {
    fn lane<'a>(&'a mut self, job: &'a mut Job) -> Lane<'a> {
        Lane {
            queue: &mut job.queue,
            queue_idx: job.queue_idx,
            in_flight: &mut self.in_flight,
            disk: &mut job.disk,
            rate_limiter: &job.rate_limiter,
            io_throttled: &mut self.io_throttled,
            mem: &job.mem,
            interrupt: job.interrupt.as_ref(),
            metrics: &job.metrics,
        }
    }

    /// Takes the queue's requests unless the ring is full or the limiter is empty.
    fn take(&mut self, job: &mut Job, hold_notifications: bool) -> bool {
        if self.io_throttled {
            job.metrics.io_engine_throttled_events.inc();
            return false;
        }
        if job.rate_limiter.lock().unwrap().is_blocked() {
            job.metrics.rate_limiter_throttled_events.inc();
            return false;
        }
        self.lane(job)
            .process(hold_notifications)
            .expect("block: invalid avail ring index")
    }

    /// Returns the requests the ring completed to the guest, then takes what it queued meanwhile.
    /// Returns whether any completed.
    fn complete(&mut self, job: &mut Job, hold_notifications: bool) -> bool {
        let FileEngine::Async(engine) = &mut job.disk.file_engine else {
            return false;
        };
        let mut finished = Vec::new();
        complete(engine, &job.mem, &job.metrics, |f| finished.push(f));
        if finished.is_empty() {
            return false;
        }
        self.in_flight -= u32::try_from(finished.len()).unwrap();
        self.io_throttled = false;
        let mut lane = self.lane(job);
        for f in &finished {
            lane.add_used(f);
        }
        lane.signal_used();
        self.take(job, hold_notifications);
        true
    }

    /// After the device returned requests, waits up to `job.poll` for the guest's next ones with
    /// notifications left off, so that taking them costs the guest no exit, then turns
    /// notifications back on.
    fn poll(&mut self, job: &mut Job) {
        let start = Instant::now();
        while start.elapsed() < job.poll {
            if self.io_throttled || job.rate_limiter.lock().unwrap().is_blocked() {
                break;
            }
            if !job.queue.is_empty() {
                self.take(job, true);
                break;
            }
            if self.in_flight == 0 || !self.complete(job, true) {
                std::hint::spin_loop();
            }
        }
        self.take(job, false);
    }

    /// Finishes every request in flight, returning each to the guest.
    fn drain(&mut self, job: &mut Job) {
        while self.in_flight > 0 {
            let FileEngine::Async(engine) = &mut job.disk.file_engine else {
                return;
            };
            if let Err(err) = engine.drain(false) {
                error!("block: failed to drain the ring: {err:?}");
                return;
            }
            let FileEngine::Async(engine) = &mut job.disk.file_engine else {
                return;
            };
            let mut finished = Vec::new();
            complete(engine, &job.mem, &job.metrics, |f| finished.push(f));
            self.in_flight -= u32::try_from(finished.len()).unwrap();
            let mut lane = self.lane(job);
            for f in &finished {
                lane.add_used(f);
            }
            lane.signal_used();
        }
    }
}

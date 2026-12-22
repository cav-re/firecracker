// Copyright 2026 Pixec. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Processing of one request queue, shared by the device's event loop and its I/O threads.

use std::sync::Mutex;

use super::device::DiskProperties;
use super::io::{self as block_io, AsyncFileEngine, FileEngine};
use super::metrics::BlockDeviceMetrics;
use super::request::{FinishedRequest, IoErr, ProcessingResult, Request};
use crate::devices::virtio::queue::{InvalidAvailIdx, Queue};
use crate::devices::virtio::transport::{VirtioInterrupt, VirtioInterruptType};
use crate::logger::{IncMetric, error};
use crate::rate_limiter::RateLimiter;
use crate::vstate::memory::GuestMemoryMmap;

/// A request queue with what serving it takes.
#[derive(Debug)]
pub(crate) struct Lane<'a> {
    pub queue: &'a mut Queue,
    pub queue_idx: u16,
    /// The queue's requests submitted to the I/O engine and not yet completed. While there are
    /// any, a completion is coming that takes the guest's next requests, so the queue leaves
    /// notifications off and spares the guest an exit per request.
    pub in_flight: &'a mut u32,
    pub disk: &'a mut DiskProperties,
    pub rate_limiter: &'a Mutex<RateLimiter>,
    /// Set when the I/O engine's ring is full; cleared by the next completion.
    pub io_throttled: &'a mut bool,
    pub mem: &'a GuestMemoryMmap,
    pub interrupt: &'a dyn VirtioInterrupt,
    pub metrics: &'a BlockDeviceMetrics,
}

impl Lane<'_> {
    /// Takes the queue's available requests. With nothing in flight and `hold_notifications`
    /// unset, turns guest notifications back on before looking for the last time; set, the
    /// caller polls the queue and turns them on itself. Returns whether it took any request.
    pub fn process(&mut self, hold_notifications: bool) -> Result<bool, InvalidAvailIdx> {
        if !self.queue.ready {
            return Ok(false);
        }
        let mut used_any = false;
        let mut took_any = false;
        {
            let mut rate_limiter = self.rate_limiter.lock().unwrap();
            loop {
                let head = match *self.in_flight == 0 && !hold_notifications {
                    true => self.queue.pop_or_enable_notification()?,
                    false => self.queue.pop()?,
                };
                let Some(head) = head else {
                    break;
                };
                self.metrics
                    .remaining_reqs_count
                    .add(self.queue.len().into());
                let result = match Request::parse(&head, self.mem, self.disk.nsectors) {
                    Ok(request) => {
                        if request.rate_limit(&mut rate_limiter) {
                            // Leave the request in the avail ring until the limiter refills.
                            self.queue.undo_pop();
                            self.metrics.rate_limiter_throttled_events.inc();
                            break;
                        }
                        request.process(
                            self.disk,
                            self.queue_idx,
                            head.index,
                            self.mem,
                            self.metrics,
                        )
                    }
                    Err(err) => {
                        error!("Failed to parse available descriptor chain: {:?}", err);
                        self.metrics.execute_fails.inc();
                        ProcessingResult::Executed(FinishedRequest {
                            num_bytes_to_mem: 0,
                            queue_idx: self.queue_idx,
                            desc_idx: head.index,
                        })
                    }
                };
                match result {
                    ProcessingResult::Submitted => {
                        took_any = true;
                        *self.in_flight += 1;
                    }
                    ProcessingResult::Throttled => {
                        self.queue.undo_pop();
                        *self.io_throttled = true;
                        break;
                    }
                    ProcessingResult::Executed(finished) => {
                        took_any = true;
                        used_any = true;
                        self.add_used(&finished);
                    }
                }
            }
        }

        if used_any {
            self.signal_used();
        }
        if let FileEngine::Async(ref mut engine) = self.disk.file_engine
            && let Err(err) = engine.kick_submission_queue()
        {
            error!("BlockError submitting pending block requests: {:?}", err);
        }
        if !took_any {
            self.metrics.no_avail_buffer.inc();
        }
        Ok(took_any)
    }

    /// Puts a finished request in the used ring; [`Self::signal_used`] publishes it.
    pub fn add_used(&mut self, finished: &FinishedRequest) {
        self.queue
            .add_used(finished.desc_idx, finished.num_bytes_to_mem)
            .unwrap_or_else(|err| {
                error!(
                    "Failed to add available descriptor head {}: {}",
                    finished.desc_idx, err
                )
            });
    }

    /// Publishes the used ring and interrupts the guest if it asked to be.
    pub fn signal_used(&mut self) {
        self.queue.advance_used_ring_idx();
        if self.queue.prepare_kick() {
            self.interrupt
                .trigger(VirtioInterruptType::Queue(self.queue_idx))
                .unwrap_or_else(|_| self.metrics.event_fails.inc());
        }
    }
}

/// Finishes the requests `engine` completed, handing each to `done`.
pub(crate) fn complete(
    engine: &mut AsyncFileEngine,
    mem: &GuestMemoryMmap,
    metrics: &BlockDeviceMetrics,
    mut done: impl FnMut(FinishedRequest),
) {
    loop {
        match engine.pop(mem) {
            Err(error) => {
                error!("Failed to read completed io_uring entry: {:?}", error);
                break;
            }
            Ok(None) => break,
            Ok(Some(cqe)) => {
                let res = cqe.result().map_err(|error| {
                    IoErr::FileEngine(block_io::BlockIoError::Async(block_io::AsyncIoError::IO(
                        error,
                    )))
                });
                done(cqe.user_data().finish(mem, res, metrics));
            }
        }
    }
}

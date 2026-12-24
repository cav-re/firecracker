// Copyright 2026 Pixec. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The virtio-input device models: the guest's config space selections and reads, which pick
//! the strings, bitmaps and absolute axis ranges each device reports, between host events
//! queued and delivered.

#![no_main]

use burrow_display::input::{Input, InputEvent, Kind};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&kind, mut rest)) = data.split_first() else {
        return;
    };
    let mut input = Input::new(Kind::ALL[usize::from(kind) % Kind::ALL.len()]);
    // Each operation: a kind byte, an offset byte, a length byte, then that many bytes. The
    // transport bounds a config access by the config space, so its offset is a byte.
    while let Some((&[op, offset, len], tail)) = rest.split_first_chunk::<3>() {
        let len = usize::from(len).min(tail.len());
        let (body, tail) = tail.split_at(len);
        rest = tail;
        match op % 4 {
            0 => input.write_config(u64::from(offset), body),
            1 => {
                let mut out = vec![0u8; len];
                input.read_config(u64::from(offset), &mut out);
            }
            2 => {
                let events: Vec<InputEvent> = body
                    .chunks_exact(8)
                    .map(|event| {
                        InputEvent::new(
                            u16::from_le_bytes([event[0], event[1]]),
                            u16::from_le_bytes([event[2], event[3]]),
                            i32::from_le_bytes([event[4], event[5], event[6], event[7]]),
                        )
                    })
                    .collect();
                input.push(&events);
            }
            _ => {
                if let Some(event) = input.peek() {
                    let _ = event.to_bytes();
                    input.pop();
                }
            }
        }
    }
    let _ = Input::restore(input.state());
});

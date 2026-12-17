// Copyright 2026 Pixec
// SPDX-License-Identifier: Apache-2.0

use serde::{Deserialize, Serialize};

/// A display with a keyboard and a tablet, served on `socket`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayConfig {
    /// Preferred width in pixels.
    pub width: u32,
    /// Preferred height in pixels.
    pub height: u32,
    /// Where the display socket is created, relative to the working directory.
    pub socket: String,
}

/// Errors in a display configuration.
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum DisplayConfigError {
    /// {0}x{1} is not a mode the display can have
    InvalidMode(u32, u32),
}

impl DisplayConfig {
    /// Validates the configuration.
    pub fn validate(&self) -> Result<(), DisplayConfigError> {
        match burrow_display::is_valid_mode(self.width, self.height) {
            true => Ok(()),
            false => Err(DisplayConfigError::InvalidMode(self.width, self.height)),
        }
    }
}

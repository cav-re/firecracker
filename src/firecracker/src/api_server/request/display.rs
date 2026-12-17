// Copyright 2026 Pixec
// SPDX-License-Identifier: Apache-2.0

use vmm::rpc_interface::VmmAction;
use vmm::vmm_config::display::DisplayConfig;

use super::super::parsed_request::{ParsedRequest, RequestError};
use super::Body;

pub(crate) fn parse_put_display(body: &Body) -> Result<ParsedRequest, RequestError> {
    let cfg = serde_json::from_slice::<DisplayConfig>(body.raw())?;
    Ok(ParsedRequest::new_sync(VmmAction::SetDisplay(cfg)))
}

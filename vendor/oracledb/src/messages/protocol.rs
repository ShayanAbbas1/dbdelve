//-----------------------------------------------------------------------------
// Copyright (c) 2026, Oracle and/or its affiliates.
//
// This software is dual-licensed to you under the Universal Permissive License
// (UPL) 1.0 as shown at https://oss.oracle.com/licenses/upl and Apache License
// 2.0 as shown at http://www.apache.org/licenses/LICENSE-2.0. You may choose
// either license.
//
// If you elect to accept the software under the Apache License, Version 2.0,
// the following applies:
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//-----------------------------------------------------------------------------

//-----------------------------------------------------------------------------
// protocol.rs
//
// Defines the structure used for sending and receiving the protocol message.
// This is the second message sent to the database while establishing a
// connection and can be combined with the data types and auth messages when
// fast authentication is available.
// -----------------------------------------------------------------------------

use crate::client::Client;
use crate::constants;
use crate::error::Error;
use crate::messages::Message;
use crate::response::Response;
use crate::write_buffer::WriteBuffer;

pub struct ProtocolMessage {
    charset_id: u16,
    ncharset_id: u16,
    server_compile_caps: Vec<u8>,
    server_runtime_caps: Vec<u8>,
}

fn fdo_charset(fdo: &[u8]) -> Result<u16, Error> {
    let offsets = fdo.get(5..7).ok_or_else(Error::unexpected_result)?;
    let pos = 9 + usize::from(offsets[0]) + usize::from(offsets[1]);
    let bytes = fdo.get(pos..pos + 2).ok_or_else(Error::unexpected_result)?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}

impl ProtocolMessage {
    pub fn new() -> Self {
        Self {
            charset_id: 0,
            ncharset_id: 0,
            server_compile_caps: Vec::<u8>::new(),
            server_runtime_caps: Vec::<u8>::new(),
        }
    }

    fn skip_array(&mut self, resp: &mut Response) -> Result<(), Error> {
        loop {
            let byte = resp.read_u8()?;
            if byte == 0 {
                break;
            }
        }
        Ok(())
    }
}

impl Message for ProtocolMessage {
    fn deserialize_ttc_message(
        &mut self,
        _client: &Client,
        resp: &mut Response,
        message_type: u8,
    ) -> Result<(), Error> {
        if message_type != constants::TTC_MSG_TYPE_PROTOCOL {
            return Err(resp.unknown_ttc_message_type(message_type));
        }
        self.skip_array(resp)?; // protocol message version
        self.skip_array(resp)?; // server banner
        self.charset_id = resp.read_u16le()?;
        resp.advance(1)?; // skip server flags
        let num_elem = resp.read_u16le()?;
        if num_elem > 0 {
            let graph_len = usize::from(num_elem) * 5;
            resp.advance(graph_len)?; // character set graph
        }
        let fdo_len = resp.read_u16be()? as usize;
        // dbdelve patch: offsets are relative to the declared FDO.
        // They cannot borrow bytes from the capabilities following it.
        self.ncharset_id = fdo_charset(resp.read_bytes(fdo_len)?)?;
        self.server_compile_caps = resp.read_bytes_with_length()?.into();
        self.server_runtime_caps = resp.read_bytes_with_length()?.into();
        Ok(())
    }

    fn is_final_ttc_message_type(
        &self,
        _client: &Client,
        _message_type: u8,
    ) -> bool {
        true
    }

    /// Called after the message has been deserialized. The capabilities of the
    /// client are adjusted based on the capabilities of the server.
    fn post_deserialize(
        &mut self,
        client: &mut Client,
        _resp: &mut Response,
    ) -> Result<(), Error> {
        client.set_charset_ids(self.charset_id, self.ncharset_id);
        if !self.server_compile_caps.is_empty() {
            client.adjust_for_server_compile_caps(&self.server_compile_caps);
        }
        if !self.server_runtime_caps.is_empty() {
            client.adjust_for_server_runtime_caps(&self.server_runtime_caps);
        }
        Ok(())
    }

    fn serialize(&self, _client: &Client, buf: &mut WriteBuffer) {
        buf.write_u8(constants::TTC_MSG_TYPE_PROTOCOL);
        buf.write_u8(6); // protocol message version
        buf.write_u8(0); // "array" terminator
        buf.write_str(constants::DRIVER_NAME);
        buf.write_u8(0); // "NULL" terminator
    }
}

// dbdelve patch
#[test]
fn fdo_charset_stays_within_its_declared_field() {
    let mut fdo = [0; 13];
    fdo[5] = 1;
    fdo[6] = 1;
    fdo[11..].copy_from_slice(&873u16.to_be_bytes());
    assert_eq!(fdo_charset(&fdo).unwrap(), 873);
    assert!(fdo_charset(&fdo[..12]).is_err());
    assert!(fdo_charset(&fdo[..5]).is_err());
}

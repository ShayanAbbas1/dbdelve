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
// auth.rs
//
// Defines the structure used for sending and receiving the auth message.
// This is the fourth (and fifth) messages sent to the database while
// establishing a connection and can be combined with the protocol and data
// types messages when fast authentication is available.
// -----------------------------------------------------------------------------

use aes::cipher::block_padding::NoPadding;
use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit};
use rand::RngExt;
use sha2::Digest;
use std::collections::HashMap;

use crate::client::Client;
use crate::constants;
use crate::error::Error;
use crate::messages::Message;
use crate::ora_version::OracleVersion;
use crate::response::Response;
use crate::write_buffer::WriteBuffer;

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes192CbcDec = cbc::Decryptor<aes::Aes192>;
type Aes192CbcEnc = cbc::Encryptor<aes::Aes192>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;
type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;

struct Pair {
    key: String,
    value: String,
    flags: u32,
}

impl Pair {
    fn new(key: &str, value: &str, flags: u32) -> Pair {
        Pair { key: String::from(key), value: String::from(value), flags }
    }
}

// dbdelve patch: AES-128 too, the key size of the 10G verifier.
fn decrypt_cbc(key: &[u8], encrypted_text: &[u8], plain_text: &mut [u8]) {
    let iv = [0u8; 16];
    let plain_text = &mut plain_text[..encrypted_text.len()];
    match key.len() {
        16 => Aes128CbcDec::new_from_slices(key, &iv)
            .unwrap()
            .decrypt_padded_b2b::<NoPadding>(encrypted_text, plain_text),
        24 => Aes192CbcDec::new_from_slices(key, &iv)
            .unwrap()
            .decrypt_padded_b2b::<NoPadding>(encrypted_text, plain_text),
        _ => Aes256CbcDec::new_from_slices(key, &iv)
            .unwrap()
            .decrypt_padded_b2b::<NoPadding>(encrypted_text, plain_text),
    }
    .unwrap();
}

fn encrypt_cbc(key: &[u8], plain_text: &[u8], encrypted_text: &mut [u8]) {
    let iv = [0u8; 16];
    match key.len() {
        16 => Aes128CbcEnc::new_from_slices(key, &iv)
            .unwrap()
            .encrypt_padded_b2b::<NoPadding>(plain_text, encrypted_text),
        24 => Aes192CbcEnc::new_from_slices(key, &iv)
            .unwrap()
            .encrypt_padded_b2b::<NoPadding>(plain_text, encrypted_text),
        _ => Aes256CbcEnc::new_from_slices(key, &iv)
            .unwrap()
            .encrypt_padded_b2b::<NoPadding>(plain_text, encrypted_text),
    }
    .unwrap();
}

// dbdelve patch: the 10G verifier. DES-CBC over the upper-cased user name and
// password as UTF-16BE, first under a fixed key and then under that result. The
// 8-byte hash, zero padded, is the AES-128 key of the session key exchange.
// ponytail: Unicode upper-casing stands in for the database character set's, so
// a non-ASCII password may be refused.
fn verifier_10g(user: &str, password: &[u8]) -> [u8; 16] {
    let user = user.trim_matches('"');
    let text = format!("{user}{}", String::from_utf8_lossy(password));
    let mut input: Vec<u8> = text
        .to_uppercase()
        .encode_utf16()
        .flat_map(u16::to_be_bytes)
        .collect();
    input.resize(input.len().next_multiple_of(8), 0);
    let mut output = vec![0u8; input.len()];
    let mut key = [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef];
    for _ in 0..2 {
        cbc::Encryptor::<des::Des>::new_from_slices(&key, &[0u8; 8])
            .unwrap()
            .encrypt_padded_b2b::<NoPadding>(&input, &mut output)
            .unwrap();
        key.copy_from_slice(&output[output.len() - 8..]);
    }
    let mut password_key = [0u8; 16];
    password_key[..8].copy_from_slice(&key);
    password_key
}

fn get_derived_key(
    key: &[u8],
    salt: &[u8],
    iterations: u32,
    derived_key: &mut [u8],
) {
    pbkdf2::pbkdf2_hmac::<sha2::Sha512>(key, salt, iterations, derived_key);
}

pub struct AuthMessage {
    pub session_data: HashMap<String, String>,
    pairs: Vec<Pair>,
    combo_key: Option<Vec<u8>>,
    resend_needed: bool,
    verifier_type: u32,
}

impl AuthMessage {
    /// Adds a key/value pair to the list of key/value pairs being sent to the
    /// database during authentication.
    fn add_pair(&mut self, key: &str, value: &str, flags: u32) {
        self.pairs.push(Pair::new(key, value, flags));
    }

    /// Adds a key/value pair to the list of key/value pairs being sent to the
    /// database during authentication, but hex encodes the binary value first.
    fn add_pair_binary(&mut self, key: &str, value: &[u8], flags: u32) {
        let str_value = base16ct::upper::encode_string(value);
        self.add_pair(key, &str_value, flags);
    }

    /// Encrypts a password and adds a key/value pair containing the encrypted
    /// password.
    fn encrypt_password(
        &mut self,
        key: &str,
        password: &[u8],
        combo_key: &[u8],
    ) {
        let pad_amount = 16 - password.len() % 16;
        let mut padded_input = vec![0u8; password.len() + pad_amount + 16];
        rand::rng().fill(&mut padded_input[..16]);
        padded_input[16..16 + password.len()].copy_from_slice(password);
        let offset = password.len() + 16;
        let pad_byte: u8 = pad_amount.try_into().unwrap();
        for i in 0..pad_amount {
            padded_input[offset + i] = pad_byte;
        }
        let mut output_val = vec![0u8; padded_input.len()];
        encrypt_cbc(combo_key, &padded_input, &mut output_val);
        self.add_pair_binary(key, &output_val[..], 0);
    }

    /// Encrypts the main password (and the new password, if applicable).
    fn encrypt_passwords(&mut self, client: &mut Client, combo_key: &[u8]) {
        self.encrypt_password(
            "AUTH_PASSWORD",
            &client.config().get_password_bytes(),
            combo_key,
        );
        if let Some(new_password) = client.config().get_new_password_bytes() {
            self.encrypt_password(
                "AUTH_NEWPASSWORD",
                &new_password,
                combo_key,
            );
        }
    }

    /// Generates the password verifier and the various keys required by the
    /// server for validation.
    fn generate_verifier(&mut self, client: &mut Client) {
        // create password hash; the 11g verifier uses SHA-1 (padded to a 24
        // byte AES-192 key), whereas the 12c verifier uses PBKDF2/SHA-512
        let mut password_key = [0u8; 64];
        let password_bytes = client.config().get_password_bytes();
        let verifier_data = base16ct::upper::decode_vec(
            self.session_data.get("AUTH_VFR_DATA").unwrap(),
        )
        .unwrap();
        let is_12c = self.verifier_type == constants::VERIFIER_TYPE_12C;
        // dbdelve patch: 10G has no salt and hashes the user name too.
        let is_10g = self.verifier_type == constants::VERIFIER_TYPE_10G;
        let password_hash = if is_10g {
            let user = client.config().user().unwrap();
            verifier_10g(user, &password_bytes).to_vec()
        } else if is_12c {
            let iterations: u32 = self
                .session_data
                .get("AUTH_PBKDF2_VGEN_COUNT")
                .unwrap()
                .parse()
                .unwrap();
            let mut salt = verifier_data.to_vec();
            salt.extend(b"AUTH_PBKDF2_SPEEDY_KEY");
            get_derived_key(
                &password_bytes,
                &salt,
                iterations,
                &mut password_key,
            );
            let mut hasher = sha2::Sha512::new();
            hasher.update(password_key);
            hasher.update(verifier_data);
            hasher.finalize()[..32].to_vec()
        } else {
            let mut hasher = sha1::Sha1::new();
            hasher.update(&password_bytes);
            hasher.update(verifier_data);
            let mut password_hash = hasher.finalize().to_vec();
            password_hash.extend([0u8; 4]);
            password_hash
        };

        // decrypt first half of session key
        let server_session_key = base16ct::upper::decode_vec(
            self.session_data.get("AUTH_SESSKEY").unwrap(),
        )
        .unwrap();
        let session_key_len = server_session_key.len();
        let mut session_key_part_a = vec![0u8; session_key_len];
        decrypt_cbc(
            &password_hash,
            &server_session_key,
            &mut session_key_part_a,
        );

        // generate second half of session key
        let mut session_key_part_b = vec![0u8; session_key_len];
        rand::rng().fill(&mut session_key_part_b[..]);
        let mut session_key = vec![0; session_key_len];
        encrypt_cbc(&password_hash, &session_key_part_b, &mut session_key);
        self.add_pair_binary("AUTH_SESSKEY", &session_key, 1);

        // generate combo key
        let combo_key = if session_key_len == 48 {
            let mut buf = [0u8; 24];
            for i in 16..40 {
                buf[i - 16] = session_key_part_a[i] ^ session_key_part_b[i];
            }
            let mut combo_key = md5::Md5::digest(&buf[..16]).to_vec();
            combo_key.extend(md5::Md5::digest(&buf[16..]));
            combo_key.truncate(24);
            combo_key
        } else {
            let key_len = match self.verifier_type {
                constants::VERIFIER_TYPE_10G => 16,
                constants::VERIFIER_TYPE_12C => 32,
                _ => 24,
            };
            let mut raw_temp_key = session_key_part_b[..key_len].to_vec();
            raw_temp_key.extend_from_slice(&session_key_part_a[..key_len]);
            let temp_key_str = base16ct::upper::encode_string(&raw_temp_key);
            let temp_key = temp_key_str.as_bytes();
            let mut combo_key = vec![0u8; 32];
            let iterations: u32 = self
                .session_data
                .get("AUTH_PBKDF2_SDER_COUNT")
                .unwrap()
                .parse()
                .unwrap();
            let salt = base16ct::upper::decode_vec(
                self.session_data.get("AUTH_PBKDF2_CSK_SALT").unwrap(),
            )
            .unwrap();
            get_derived_key(temp_key, &salt, iterations, &mut combo_key);
            combo_key.truncate(key_len);
            combo_key
        };

        // generate speedy key (12c only)
        if is_12c {
            let mut temp_speedy_key = [0u8; 80];
            rand::rng().fill(&mut temp_speedy_key[..16]);
            temp_speedy_key[16..].copy_from_slice(&password_key);
            let mut speedy_key = [0u8; 80];
            encrypt_cbc(&combo_key, &temp_speedy_key, &mut speedy_key);
            self.add_pair_binary("AUTH_PBKDF2_SPEEDY_KEY", &speedy_key, 0);
        }

        // encrypt passwords and store combo key for later use
        self.encrypt_passwords(client, &combo_key);
        self.combo_key = Some(combo_key);
    }

    /// Returns the alter session statement that is sent during the initial
    /// connection to the database. This includes the directive to change the
    /// session time zone to match the time zone in use by the system.
    fn get_alter_session_statement(&self) -> String {
        let tz_repr = if let Ok(value) = std::env::var("ORA_SDTZ")
            && !value.is_empty()
        {
            match value.to_uppercase().as_str() {
                "LOCAL" | "DBTIMEZONE" => value,
                _ => crate::enquote_literal(&value),
            }
        } else {
            let offset_seconds =
                chrono::Local::now().offset().local_minus_utc();
            let tz_hour = offset_seconds / 3600;
            let tz_minute = (offset_seconds - (tz_hour * 3600)) / 60;
            if tz_hour < 0 || tz_minute < 0 {
                format!("'-{:02}:{:02}'", tz_hour.abs(), tz_minute.abs())
            } else {
                format!("'+{:02}:{:02}'", tz_hour, tz_minute)
            }
        };
        format!("ALTER SESSION SET TIME_ZONE={}\0", tz_repr)
    }

    /// Returns the authorization mode to use when performing authentication.
    fn get_auth_mode(&self, client: &Client) -> u32 {
        let mut auth_mode: u32 = 0;
        if self.get_is_phase_one() {
            auth_mode |= constants::TTC_AUTH_MODE_LOGON;
        } else {
            auth_mode |= constants::TTC_AUTH_MODE_WITH_PASSWORD;
            if client.config().get_new_password_bytes().is_some() {
                auth_mode |= constants::TTC_AUTH_MODE_CHANGE_PASSWORD;
            } else {
                auth_mode |= constants::TTC_AUTH_MODE_LOGON;
            }
        }
        let user_auth_mode = client.config().auth_mode();
        if user_auth_mode & constants::AUTH_MODE_SYSASM != 0 {
            auth_mode |= constants::TTC_AUTH_MODE_SYSASM;
        }
        if user_auth_mode & constants::AUTH_MODE_SYSBKP != 0 {
            auth_mode |= constants::TTC_AUTH_MODE_SYSBKP;
        }
        if user_auth_mode & constants::AUTH_MODE_SYSDBA != 0 {
            auth_mode |= constants::TTC_AUTH_MODE_SYSDBA;
        }
        if user_auth_mode & constants::AUTH_MODE_SYSDGD != 0 {
            auth_mode |= constants::TTC_AUTH_MODE_SYSDGD;
        }
        if user_auth_mode & constants::AUTH_MODE_SYSKMT != 0 {
            auth_mode |= constants::TTC_AUTH_MODE_SYSKMT;
        }
        if user_auth_mode & constants::AUTH_MODE_SYSOPER != 0 {
            auth_mode |= constants::TTC_AUTH_MODE_SYSOPER;
        }
        if user_auth_mode & constants::AUTH_MODE_SYSRAC != 0 {
            auth_mode |= constants::TTC_AUTH_MODE_SYSRAC;
        }
        auth_mode
    }

    /// Returns whether phase one authorization is taking place or phase two
    /// authorization. Phase one is only used on logon.
    fn get_is_phase_one(&self) -> bool {
        self.combo_key.is_none() && self.session_data.is_empty()
    }

    // dbdelve patch: validate the complete first reply before the
    // infallible request builder consumes its fields. Never include
    // authentication data in an error.
    fn validate_challenge(&self) -> Result<(), Error> {
        let hex_len = |name: &str| {
            let value = self.session_data.get(name).ok_or_else(Error::unexpected_result)?;
            if value.is_empty() || !value.len().is_multiple_of(2)
                || !value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'A'..=b'F'))
            {
                return Err(Error::unexpected_result());
            }
            Ok(value.len() / 2)
        };
        let count = |name: &str| {
            self.session_data.get(name)
                .and_then(|s| s.parse::<std::num::NonZeroU32>().ok())
                .ok_or_else(Error::unexpected_result)
        };
        // dbdelve patch: 10G has no salt, so its verifier data may be empty.
        // Anything else is still decoded, so it must still be hex.
        let is_10g = self.verifier_type == constants::VERIFIER_TYPE_10G;
        let no_salt = self
            .session_data
            .get("AUTH_VFR_DATA")
            .is_some_and(String::is_empty);
        if !(is_10g && no_salt) {
            hex_len("AUTH_VFR_DATA")?;
        }
        let length = hex_len("AUTH_SESSKEY")?;
        if length < 32 || !length.is_multiple_of(16) {
            return Err(Error::unexpected_result());
        }
        if self.verifier_type == constants::VERIFIER_TYPE_12C {
            count("AUTH_PBKDF2_VGEN_COUNT")?;
        }
        if length != 48 {
            count("AUTH_PBKDF2_SDER_COUNT")?;
            hex_len("AUTH_PBKDF2_CSK_SALT")?;
        }
        Ok(())
    }

    /// Returns the TTC meessage type to use when sending the request to the
    /// database.
    fn get_ttc_message_type(&self) -> u8 {
        if self.get_is_phase_one() {
            constants::TTC_RPC_AUTH_PHASE_ONE
        } else {
            constants::TTC_RPC_AUTH_PHASE_TWO
        }
    }

    /// Writes a key/value pair to the network buffers.
    fn write_pair(&self, buf: &mut WriteBuffer, pair: &Pair) {
        let key_bytes = pair.key.as_bytes();
        let value_bytes = pair.value.as_bytes();
        buf.write_ub4(key_bytes.len().try_into().unwrap());
        buf.write_bytes_with_length(key_bytes);
        buf.write_ub4(value_bytes.len().try_into().unwrap());
        if !value_bytes.is_empty() {
            buf.write_bytes_with_length(value_bytes);
        }
        buf.write_ub4(pair.flags);
    }

    /// Returns the domain of the database.
    pub(crate) fn get_db_domain(&self) -> String {
        if let Some(value) = self.session_data.get("AUTH_SC_DB_DOMAIN") {
            value.to_string()
        } else {
            String::new()
        }
    }

    /// Returns the name of the database.
    pub(crate) fn get_db_name(&self) -> String {
        if let Some(value) = self.session_data.get("AUTH_SC_DBUNIQUE_NAME") {
            value.to_string()
        } else {
            String::new()
        }
    }

    /// Returns the instance name used to connect to the database.
    pub(crate) fn get_instance_name(&self) -> String {
        if let Some(value) = self.session_data.get("AUTH_INSTANCENAME") {
            value.to_string()
        } else {
            String::new()
        }
    }

    /// Returns the maximum number of bytes allowed to be used in identifiers.
    pub(crate) fn get_max_identifier_length(&self) -> usize {
        if let Some(value) = self.session_data.get("AUTH_MAX_IDEN_LENGTH") {
            value.parse::<usize>().unwrap()
        } else {
            30
        }
    }

    /// Returns the maximum number of open cursors allowed by the database.
    pub(crate) fn get_max_open_cursors(&self) -> usize {
        if let Some(value) = self.session_data.get("AUTH_MAX_OPEN_CURSORS") {
            value.parse::<usize>().unwrap()
        } else {
            0
        }
    }

    /// Returns the serial number associated with the connection to the
    /// database.
    pub(crate) fn get_serial_num(&self) -> usize {
        self.session_data
            .get("AUTH_SERIAL_NUM")
            .unwrap()
            .parse::<usize>()
            .unwrap()
    }

    /// Returns the server version.
    pub(crate) fn get_server_version(&self, client: &Client) -> OracleVersion {
        let full_version_num = self
            .session_data
            .get("AUTH_VERSION_NO")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        if client.supports_ttc_field_version(
            constants::TTC_FIELD_VERSION_18_1_EXT_1,
        ) {
            OracleVersion(
                (full_version_num >> 24) & 0xff,
                (full_version_num >> 16) & 0xff,
                (full_version_num >> 12) & 0x0f,
                (full_version_num >> 4) & 0xff,
                full_version_num & 0x0f,
            )
        } else {
            OracleVersion(
                (full_version_num >> 24) & 0xff,
                (full_version_num >> 20) & 0x0f,
                (full_version_num >> 12) & 0x0f,
                (full_version_num >> 8) & 0x0f,
                full_version_num & 0x0f,
            )
        }
    }

    /// Returns the service name used to connect to the database.
    pub(crate) fn get_service_name(&self) -> String {
        if let Some(value) = self.session_data.get("AUTH_SC_SERVICE_NAME") {
            value.to_string()
        } else {
            String::new()
        }
    }

    /// Returns the session id associated with the connection to the database.
    pub(crate) fn get_session_id(&self) -> usize {
        self.session_data
            .get("AUTH_SESSION_ID")
            .unwrap()
            .parse::<usize>()
            .unwrap()
    }

    /// Creates a new auth message.
    pub(crate) fn new() -> AuthMessage {
        AuthMessage {
            session_data: HashMap::new(),
            pairs: Vec::<Pair>::new(),
            combo_key: None,
            resend_needed: false,
            verifier_type: 0,
        }
    }

    /// Sets the combo key to use for performing authentication.
    pub(crate) fn set_combo_key(&mut self, combo_key: &[u8]) {
        self.combo_key = Some(combo_key.to_vec());
    }

    /// Takes the combo key from the auth message so it can be stored
    /// elsewhere.
    pub(crate) fn take_combo_key(&mut self) -> Option<Vec<u8>> {
        self.combo_key.take()
    }
}

impl Message for AuthMessage {
    fn deserialize_return_parameters(
        &mut self,
        _client: &Client,
        resp: &mut Response,
    ) -> Result<(), Error> {
        let num_params = resp.read_ub2()?;
        for _ in 0..num_params {
            let key = resp.read_utf8_with_double_length()?.to_string();
            let value = resp.read_utf8_with_double_length()?.to_string();
            let flags = resp.read_ub4()?;
            if key == "AUTH_VFR_DATA" {
                if !matches!(
                    flags,
                    constants::VERIFIER_TYPE_10G
                        | constants::VERIFIER_TYPE_12C
                        | constants::VERIFIER_TYPE_11G_1
                        | constants::VERIFIER_TYPE_11G_2
                ) {
                    return Err(Error::not_implemented(format!(
                        "password verifier type 0x{flags:x}"
                    )));
                }
                self.verifier_type = flags;
            }
            self.session_data.insert(key, value);
        }
        Ok(())
    }

    fn post_deserialize(
        &mut self,
        _client: &mut Client,
        resp: &mut Response,
    ) -> Result<(), Error> {
        resp.check_for_error()?;
        if self.resend_needed {
            self.validate_challenge()?;
        }
        Ok(())
    }

    fn pre_process(&mut self, client: &mut Client) {
        self.pairs.clear();
        if self.get_is_phase_one() {
            self.add_pair("AUTH_TERMINAL", client.config().terminal(), 0);
            self.add_pair("AUTH_PROGRAM_NM", client.config().program(), 0);
            self.add_pair("AUTH_MACHINE", client.config().machine(), 0);
            self.add_pair("AUTH_PID", &std::process::id().to_string(), 0);
            self.add_pair("AUTH_SID", client.config().osuser(), 0);
            self.resend_needed = true;
        } else if let Some(combo_key) = self.combo_key.clone() {
            self.encrypt_passwords(client, &combo_key);
        } else {
            self.generate_verifier(client);
            self.add_pair(
                "SESSION_CLIENT_CHARSET",
                &constants::CHARSET_ID_UTF8.to_string(),
                0,
            );
            self.add_pair(
                "SESSION_CLIENT_DRIVER_NAME",
                client.config().driver_name(),
                0,
            );
            let major =
                env!("CARGO_PKG_VERSION_MAJOR").parse::<usize>().unwrap();
            let minor =
                env!("CARGO_PKG_VERSION_MINOR").parse::<usize>().unwrap();
            let patch =
                env!("CARGO_PKG_VERSION_PATCH").parse::<usize>().unwrap();
            let full_version_num = major << 24 | minor << 20 | patch << 12;
            self.add_pair(
                "SESSION_CLIENT_VERSION",
                &full_version_num.to_string(),
                0,
            );
            self.add_pair(
                "AUTH_ALTER_SESSION",
                &self.get_alter_session_statement(),
                1,
            );
            if let Some(cclass) = client.config().cclass() {
                self.add_pair("AUTH_KPPL_CONN_CLASS", cclass, 0);
            }
            if let Some(proxy_user) = client.config().proxy_user() {
                self.add_pair("PROXY_CLIENT_NAME", proxy_user, 0);
            }
            self.resend_needed = false;
        }
    }

    fn resend_needed(&self) -> bool {
        self.resend_needed
    }

    fn serialize(&self, client: &Client, buf: &mut WriteBuffer) {
        buf.write_function_header(client, self.get_ttc_message_type());
        let user_bytes = client.config().user().unwrap().as_bytes();
        buf.write_u8(1); // pointer (user)
        buf.write_ub4(user_bytes.len().try_into().unwrap());
        buf.write_ub4(self.get_auth_mode(client));
        buf.write_u8(1); // pointer (authivl)
        buf.write_ub4(self.pairs.len().try_into().unwrap());
        buf.write_u8(1); // pointer (authovl)
        buf.write_u8(1); // pointer (authovln)
        buf.write_bytes_with_length(user_bytes);
        for pair in self.pairs.iter() {
            self.write_pair(buf, pair);
        }
    }
}

// dbdelve patch: validate metadata only, without starting a login.
#[test]
fn first_reply_requires_complete_fields_before_resend() {
    let mut reply = AuthMessage::new();
    reply.verifier_type = constants::VERIFIER_TYPE_12C;
    reply.session_data.insert("AUTH_SESSKEY".into(), "00".repeat(32));
    assert!(reply.validate_challenge().is_err());
    reply.session_data.extend([
        ("AUTH_VFR_DATA".into(), "00".repeat(16)),
        ("AUTH_PBKDF2_VGEN_COUNT".into(), "1".into()),
        ("AUTH_PBKDF2_SDER_COUNT".into(), "1".into()),
        ("AUTH_PBKDF2_CSK_SALT".into(), "00".repeat(16)),
    ]);
    assert!(reply.validate_challenge().is_ok());
    for (name, bad) in [
        ("AUTH_PBKDF2_SDER_COUNT", "bad"),
        ("AUTH_PBKDF2_VGEN_COUNT", "0"),
        ("AUTH_VFR_DATA", "invalid"),
        ("AUTH_SESSKEY", "00"),
    ] {
        let value = reply.session_data.insert(name.into(), bad.into()).unwrap();
        assert!(reply.validate_challenge().is_err());
        reply.session_data.insert(name.into(), value);
    }
}

// dbdelve patch: published 10G hashes.
#[test]
fn verifier_10g_matches_known_hashes() {
    for (user, password, hash) in [
        ("SCOTT", "TIGER", "F894844C34402B67"),
        ("scott", "tiger", "F894844C34402B67"),
        ("SYSTEM", "MANAGER", "D4DF7931AB130E37"),
        ("SYS", "CHANGE_ON_INSTALL", "D4C5016086B2DC6A"),
    ] {
        let key = verifier_10g(user, password.as_bytes());
        assert_eq!(base16ct::upper::encode_string(&key[..8]), hash);
        assert_eq!(key[8..], [0u8; 8]);
    }
}

// dbdelve patch: a 10G challenge has no verifier data, but it does carry the
// PBKDF2 fields: every server the driver accepts sends them.
#[test]
fn first_reply_admits_a_10g_challenge() {
    let mut reply = AuthMessage::new();
    reply.verifier_type = constants::VERIFIER_TYPE_10G;
    reply.session_data.insert("AUTH_VFR_DATA".into(), String::new());
    reply.session_data.insert("AUTH_SESSKEY".into(), "00".repeat(32));
    assert!(reply.validate_challenge().is_err());
    reply.session_data.extend([
        ("AUTH_PBKDF2_SDER_COUNT".into(), "1".into()),
        ("AUTH_PBKDF2_CSK_SALT".into(), "00".repeat(16)),
    ]);
    assert!(reply.validate_challenge().is_ok());
    for bad in ["GG", "0"] {
        reply.session_data.insert("AUTH_VFR_DATA".into(), bad.into());
        assert!(reply.validate_challenge().is_err());
    }
}

// dbdelve patch: a whole 10G login against a real server. The account has to
// hold only that verifier: ALTER USER .. IDENTIFIED BY VALUES '<16 hex>'.
#[test]
#[ignore]
fn live_a_10g_account_logs_in_and_queries() {
    let var = |name| std::env::var(name).unwrap();
    let config = crate::config::Config::default()
        .set_user(&var("dbdelve_ORACLE_10G_USER"))
        .set_password(&var("dbdelve_ORACLE_10G_PASSWORD"))
        .set_connect_string(&var("dbdelve_ORACLE_10G_CONNECT"))
        .unwrap();
    let connection = crate::connect(config).unwrap();
    let row = connection.query_row("SELECT USER FROM dual", &[]).unwrap();
    let user: String = row.get(0).unwrap();
    assert!(user.eq_ignore_ascii_case(&var("dbdelve_ORACLE_10G_USER")));
}

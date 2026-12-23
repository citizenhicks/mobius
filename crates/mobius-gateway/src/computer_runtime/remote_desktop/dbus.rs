//! Minimal zero-dependency D-Bus wire client over Unix sockets for Linux AT-SPI2.
#![cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        reason = "Linux AT-SPI2 entrypoints are invoked by linux.rs on Linux targets"
    )
)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use crate::{Error, Result};

const MSG_METHOD_CALL: u8 = 1;
const MSG_METHOD_RETURN: u8 = 2;
const MSG_ERROR: u8 = 3;

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SIGNATURE: u8 = 8;

const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SKIP_MESSAGES: usize = 64;

/// Synchronous D-Bus connection bound to a single Unix socket with strict I/O timeouts.
pub(crate) struct DbusConnection {
    stream: UnixStream,
    serial: u32,
}

impl DbusConnection {
    /// Connects to a `unix:path=...` or `unix:abstract=...` D-Bus address and completes `Hello`.
    pub(crate) fn connect(address: &str, timeout: Duration) -> Result<Self> {
        let stream = connect_address(address, timeout)?;
        let mut connection = Self { stream, serial: 0 };
        connection.authenticate()?;
        drop(connection.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "Hello",
            "",
            &[],
        )?);
        Ok(connection)
    }

    /// Invokes a D-Bus method and returns the raw little-endian reply body bytes.
    pub(crate) fn call(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        signature: &str,
        body: &[u8],
    ) -> Result<Vec<u8>> {
        self.serial = self.serial.wrapping_add(1).max(1);
        let serial = self.serial;
        let frame = encode_method_call(
            serial,
            destination,
            path,
            interface,
            member,
            signature,
            body,
        )?;
        self.stream.write_all(&frame).map_err(dbus_io)?;
        self.stream.flush().map_err(dbus_io)?;
        for _ in 0..MAX_SKIP_MESSAGES {
            let reply = read_message(&mut self.stream)?;
            if reply.reply_serial != Some(serial) {
                continue;
            }
            if reply.msg_type == MSG_ERROR {
                let mut reader = DbusReader::new(&reply.body);
                let detail = reader
                    .read_string()
                    .unwrap_or_else(|_| "D-Bus error".into());
                return Err(Error::Internal(format!("AT-SPI2 D-Bus error: {detail}")));
            }
            if reply.msg_type == MSG_METHOD_RETURN {
                return Ok(reply.body);
            }
        }
        Err(Error::Internal("AT-SPI2 D-Bus reply timed out".into()))
    }

    fn authenticate(&mut self) -> Result<()> {
        let uid = nix::unistd::geteuid().as_raw().to_string();
        let hex_uid = crate::hex_lower(uid.as_bytes());
        self.stream
            .write_all(format!("\0AUTH EXTERNAL {hex_uid}\r\n").as_bytes())
            .map_err(dbus_io)?;
        self.stream.flush().map_err(dbus_io)?;
        let mut reader = BufReader::new(&mut self.stream);
        let mut line = String::new();
        reader.read_line(&mut line).map_err(dbus_io)?;
        if !line.starts_with("OK ") {
            return Err(Error::Internal(
                "D-Bus EXTERNAL authentication rejected".into(),
            ));
        }
        self.stream.write_all(b"BEGIN\r\n").map_err(dbus_io)?;
        self.stream.flush().map_err(dbus_io)?;
        Ok(())
    }
}

/// Little-endian D-Bus body encoder.
pub(crate) struct DbusWriter {
    bytes: Vec<u8>,
}

impl DbusWriter {
    pub(crate) fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    pub(crate) fn align(&mut self, alignment: usize) {
        let rem = self.bytes.len() % alignment;
        if rem != 0 {
            self.bytes.resize(self.bytes.len() + (alignment - rem), 0);
        }
    }

    pub(crate) fn write_u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    pub(crate) fn write_u32(&mut self, value: u32) {
        self.align(4);
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn write_i32(&mut self, value: i32) {
        self.align(4);
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn write_string(&mut self, value: &str) -> Result<()> {
        let len = u32::try_from(value.len())
            .map_err(|error| Error::Internal(format!("D-Bus string exceeds u32: {error}")))?;
        self.write_u32(len);
        self.bytes.extend_from_slice(value.as_bytes());
        self.bytes.push(0);
        Ok(())
    }

    pub(crate) fn write_signature(&mut self, value: &str) -> Result<()> {
        let len = u8::try_from(value.len())
            .map_err(|error| Error::Internal(format!("D-Bus signature exceeds u8: {error}")))?;
        self.write_u8(len);
        self.bytes.extend_from_slice(value.as_bytes());
        self.bytes.push(0);
        Ok(())
    }

    fn write_header_field(&mut self, code: u8, sig: &str, value: &str) -> Result<()> {
        self.align(8);
        self.write_u8(code);
        self.write_signature(sig)?;
        if sig == "g" {
            self.write_signature(value)
        } else {
            self.write_string(value)
        }
    }
}

/// Little-endian D-Bus body decoder.
pub(crate) struct DbusReader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> DbusReader<'a> {
    pub(crate) const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    pub(crate) const fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.offset)
    }

    pub(crate) fn align(&mut self, alignment: usize) -> Result<()> {
        let rem = self.offset % alignment;
        if rem != 0 {
            let next = self
                .offset
                .checked_add(alignment - rem)
                .ok_or_else(truncated)?;
            if next > self.bytes.len() {
                return Err(truncated());
            }
            self.offset = next;
        }
        Ok(())
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let end = self.offset.checked_add(count).ok_or_else(truncated)?;
        let slice = self.bytes.get(self.offset..end).ok_or_else(truncated)?;
        self.offset = end;
        Ok(slice)
    }

    pub(crate) fn read_u8(&mut self) -> Result<u8> {
        self.take(1)?.first().copied().ok_or_else(truncated)
    }

    pub(crate) fn read_bool(&mut self) -> Result<bool> {
        Ok(self.read_u32()? != 0)
    }

    pub(crate) fn read_u32(&mut self) -> Result<u32> {
        self.align(4)?;
        let raw: [u8; 4] = self.take(4)?.try_into().map_err(truncated_err)?;
        Ok(u32::from_le_bytes(raw))
    }

    pub(crate) fn read_i32(&mut self) -> Result<i32> {
        self.align(4)?;
        let raw: [u8; 4] = self.take(4)?.try_into().map_err(truncated_err)?;
        Ok(i32::from_le_bytes(raw))
    }

    pub(crate) fn read_string(&mut self) -> Result<String> {
        let len = usize::try_from(self.read_u32()?).map_err(truncated_err)?;
        let text = self.take(len)?;
        let _nul = self.read_u8()?;
        Ok(String::from_utf8_lossy(text).into_owned())
    }

    pub(crate) fn read_signature(&mut self) -> Result<String> {
        let len = usize::from(self.read_u8()?);
        let sig = self.take(len)?;
        let _nul = self.read_u8()?;
        Ok(String::from_utf8_lossy(sig).into_owned())
    }

    pub(crate) fn read_variant_string(&mut self) -> Result<String> {
        let sig = self.read_signature()?;
        if sig == "s" || sig == "o" {
            self.read_string()
        } else {
            Err(Error::Internal(format!(
                "unexpected D-Bus variant signature: {sig}"
            )))
        }
    }

    pub(crate) fn read_u32_array(&mut self) -> Result<Vec<u32>> {
        let byte_len = usize::try_from(self.read_u32()?).map_err(truncated_err)?;
        self.align(4)?;
        let end = self.offset.checked_add(byte_len).ok_or_else(truncated)?;
        if end > self.bytes.len() {
            return Err(truncated());
        }
        let mut values = Vec::with_capacity(byte_len / 4);
        while self.offset < end {
            values.push(self.read_u32()?);
        }
        Ok(values)
    }

    pub(crate) fn read_accessible_refs(&mut self) -> Result<Vec<(String, String)>> {
        let byte_len = usize::try_from(self.read_u32()?).map_err(truncated_err)?;
        self.align(8)?;
        let end = self.offset.checked_add(byte_len).ok_or_else(truncated)?;
        if end > self.bytes.len() {
            return Err(truncated());
        }
        let mut refs = Vec::new();
        while self.offset < end {
            self.align(8)?;
            let bus = self.read_string()?;
            let path = self.read_string()?;
            refs.push((bus, path));
        }
        Ok(refs)
    }
}

struct ParsedMessage {
    msg_type: u8,
    reply_serial: Option<u32>,
    body: Vec<u8>,
}

fn encode_method_call(
    serial: u32,
    destination: &str,
    path: &str,
    interface: &str,
    member: &str,
    signature: &str,
    body: &[u8],
) -> Result<Vec<u8>> {
    let mut fields = DbusWriter::new();
    fields.write_header_field(FIELD_PATH, "o", path)?;
    fields.write_header_field(FIELD_INTERFACE, "s", interface)?;
    fields.write_header_field(FIELD_MEMBER, "s", member)?;
    fields.write_header_field(FIELD_DESTINATION, "s", destination)?;
    if !signature.is_empty() {
        fields.write_header_field(FIELD_SIGNATURE, "g", signature)?;
    }
    let field_bytes = fields.into_bytes();
    let body_len = u32::try_from(body.len())
        .map_err(|error| Error::Internal(format!("D-Bus body exceeds u32: {error}")))?;
    let fields_len = u32::try_from(field_bytes.len())
        .map_err(|error| Error::Internal(format!("D-Bus header exceeds u32: {error}")))?;
    let mut frame = DbusWriter::new();
    frame.write_u8(b'l');
    frame.write_u8(MSG_METHOD_CALL);
    frame.write_u8(0);
    frame.write_u8(1);
    frame.write_u32(body_len);
    frame.write_u32(serial);
    frame.write_u32(fields_len);
    frame.bytes.extend_from_slice(&field_bytes);
    frame.align(8);
    frame.bytes.extend_from_slice(body);
    Ok(frame.into_bytes())
}

fn read_message(stream: &mut UnixStream) -> Result<ParsedMessage> {
    let mut fixed = [0_u8; 16];
    stream.read_exact(&mut fixed).map_err(dbus_io)?;
    let [
        endian,
        msg_type,
        _,
        _,
        b0,
        b1,
        b2,
        b3,
        _,
        _,
        _,
        _,
        f0,
        f1,
        f2,
        f3,
    ] = fixed;
    if endian != b'l' {
        return Err(Error::Internal("unsupported D-Bus endianness".into()));
    }
    let body_len = usize::try_from(u32::from_le_bytes([b0, b1, b2, b3])).map_err(truncated_err)?;
    let fields_len =
        usize::try_from(u32::from_le_bytes([f0, f1, f2, f3])).map_err(truncated_err)?;
    let pad = (8 - (fields_len % 8)) % 8;
    let total = fields_len
        .checked_add(pad)
        .and_then(|value| value.checked_add(body_len))
        .ok_or_else(truncated)?;
    if total > MAX_MESSAGE_BYTES {
        return Err(Error::Internal("D-Bus message exceeds size limit".into()));
    }
    let mut header_bytes = vec![0_u8; fields_len + pad];
    stream.read_exact(&mut header_bytes).map_err(dbus_io)?;
    let mut body = vec![0_u8; body_len];
    stream.read_exact(&mut body).map_err(dbus_io)?;
    let reply_serial = parse_reply_serial(header_bytes.get(..fields_len).ok_or_else(truncated)?)?;
    Ok(ParsedMessage {
        msg_type,
        reply_serial,
        body,
    })
}

fn parse_reply_serial(fields: &[u8]) -> Result<Option<u32>> {
    let mut reader = DbusReader::new(fields);
    let mut reply_serial = None;
    while reader.remaining() > 0 {
        reader.align(8)?;
        if reader.remaining() == 0 {
            break;
        }
        let code = reader.read_u8()?;
        let sig = reader.read_signature()?;
        match (code, sig.as_str()) {
            (FIELD_REPLY_SERIAL, "u") => reply_serial = Some(reader.read_u32()?),
            (_, "s" | "o") => {
                drop(reader.read_string()?);
            }
            (_, "g") => {
                drop(reader.read_signature()?);
            }
            (_, "u") => {
                let _ignored: u32 = reader.read_u32()?;
            }
            _ => return Ok(reply_serial),
        }
    }
    Ok(reply_serial)
}

fn connect_address(address: &str, timeout: Duration) -> Result<UnixStream> {
    let first = address.split(';').next().unwrap_or(address);
    let rest = first
        .strip_prefix("unix:")
        .ok_or_else(|| Error::Internal("unsupported D-Bus transport".into()))?;
    for pair in rest.split(',') {
        if let Some(path) = pair.strip_prefix("path=") {
            let decoded = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
            let stream = UnixStream::connect(decoded.as_ref()).map_err(dbus_io)?;
            stream.set_read_timeout(Some(timeout)).map_err(dbus_io)?;
            stream.set_write_timeout(Some(timeout)).map_err(dbus_io)?;
            return Ok(stream);
        }
        #[cfg(target_os = "linux")]
        if let Some(name) = pair.strip_prefix("abstract=") {
            use std::os::linux::net::SocketAddrExt as _;
            use std::os::unix::net::SocketAddr;
            let decoded = percent_encoding::percent_decode_str(name).decode_utf8_lossy();
            let addr = SocketAddr::from_abstract_name(decoded.as_bytes()).map_err(dbus_io)?;
            let stream = UnixStream::connect_addr(&addr).map_err(dbus_io)?;
            stream.set_read_timeout(Some(timeout)).map_err(dbus_io)?;
            stream.set_write_timeout(Some(timeout)).map_err(dbus_io)?;
            return Ok(stream);
        }
    }
    Err(Error::Internal(
        "D-Bus address has no Unix socket path".into(),
    ))
}

fn dbus_io(error: impl std::fmt::Display) -> Error {
    Error::Internal(format!("AT-SPI2 D-Bus I/O: {error}"))
}

fn truncated() -> Error {
    Error::Internal("truncated D-Bus frame".into())
}

fn truncated_err(error: impl std::fmt::Display) -> Error {
    Error::Internal(format!("truncated D-Bus frame: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_call_and_reply_roundtrip_wire_encoding() {
        let mut body = DbusWriter::new();
        body.write_string("org.a11y.atspi.Accessible").unwrap();
        body.write_string("Name").unwrap();
        let frame = encode_method_call(
            7,
            ":1.42",
            "/org/a11y/atspi/accessible/root",
            "org.freedesktop.DBus.Properties",
            "Get",
            "ss",
            &body.into_bytes(),
        )
        .unwrap();
        assert_eq!(frame[0], b'l');
        assert_eq!(frame[1], MSG_METHOD_CALL);
        let serial = u32::from_le_bytes([frame[8], frame[9], frame[10], frame[11]]);
        assert_eq!(serial, 7);

        let mut fields = DbusWriter::new();
        fields.align(8);
        fields.write_u8(FIELD_REPLY_SERIAL);
        fields.write_signature("u").unwrap();
        fields.write_u32(7);
        assert_eq!(parse_reply_serial(&fields.into_bytes()).unwrap(), Some(7));
    }

    #[test]
    fn reader_decodes_accessible_refs_and_u32_arrays() {
        let mut inner = DbusWriter::new();
        inner.align(8);
        inner.write_string(":1.5").unwrap();
        inner.write_string("/org/a11y/atspi/accessible/1").unwrap();
        inner.align(8);
        inner.write_string(":1.5").unwrap();
        inner.write_string("/org/a11y/atspi/accessible/2").unwrap();
        let inner_bytes = inner.into_bytes();

        let mut msg = DbusWriter::new();
        msg.write_u32(u32::try_from(inner_bytes.len()).unwrap());
        msg.align(8);
        msg.bytes.extend_from_slice(&inner_bytes);
        let bytes = msg.into_bytes();

        let mut reader = DbusReader::new(&bytes);
        let refs = reader.read_accessible_refs().unwrap();
        assert_eq!(
            refs,
            vec![
                (":1.5".into(), "/org/a11y/atspi/accessible/1".into()),
                (":1.5".into(), "/org/a11y/atspi/accessible/2".into()),
            ]
        );
    }
}

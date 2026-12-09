use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use acop::{Error, Result};
use serde_json::Value;

use super::{part, parts, visible_message};

#[derive(Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct FactorySessionHeader {
    pub id: Option<String>,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub first_timestamp: Option<String>,
    pub last_timestamp: Option<String>,
}

impl FactorySessionHeader {
    pub(super) fn observe_start(&mut self, row: &Value) {
        for (key, slot) in [
            ("id", &mut self.id),
            ("title", &mut self.title),
            ("cwd", &mut self.cwd),
        ] {
            if slot.is_none() {
                *slot = row[key]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned);
            }
        }
    }
    pub(super) fn observe_time(&mut self, row: &Value) {
        if let Some(ts) = row["timestamp"].as_str() {
            if self.first_timestamp.is_none() {
                self.first_timestamp = Some(ts.into());
            }
            self.last_timestamp = Some(ts.into());
        }
    }
}

const WINDOW: u64 = 64 * 1024;

/// Probe complete rows within 64 KiB of each end (never the middle).
/// `None` means neither window contained a recognizable transcript row;
/// missing facts, including timestamps beyond these windows, stay absent.
pub fn probe_session_header(path: &Path) -> Result<Option<FactorySessionHeader>> {
    let file = File::open(path).map_err(Error::io(path))?;
    let len = file.metadata().map_err(Error::io(path))?.len();
    probe(file, len).map_err(Error::io(path))
}

fn probe(mut file: impl Read + Seek, len: u64) -> std::io::Result<Option<FactorySessionHeader>> {
    let mut header = FactorySessionHeader::default();
    let mut buf = Vec::new();
    if len <= 2 * WINDOW {
        (&mut file).take(len).read_to_end(&mut buf)?;
        return Ok(observe(&buf, &mut header).then_some(header));
    }
    (&mut file).take(WINDOW).read_to_end(&mut buf)?;
    let leading = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let first = observe(&buf[..leading], &mut header);
    buf.clear();
    file.seek(SeekFrom::Start(len - WINDOW - 1))?;
    file.take(WINDOW + 1).read_to_end(&mut buf)?;
    let trailing = buf
        .iter()
        .position(|b| *b == b'\n')
        .map_or(buf.len(), |i| i + 1);
    let mut tail = FactorySessionHeader::default();
    let last = observe(&buf[trailing..], &mut tail);
    header.last_timestamp = tail.last_timestamp;
    header.id = header.id.or(tail.id);
    header.title = header.title.or(tail.title);
    header.cwd = header.cwd.or(tail.cwd);
    Ok((first || last).then_some(header))
}

fn observe(bytes: &[u8], h: &mut FactorySessionHeader) -> bool {
    let mut recognized = false;
    for line in bytes.split(|b| *b == b'\n') {
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        match row["type"].as_str() {
            Some("session_start") => {
                h.observe_start(&row);
                recognized = true;
            }
            Some("message")
                if visible_message(&row)
                    .is_ok_and(|msg| parts(msg).iter().any(|v| part(v).is_some())) =>
            {
                h.observe_time(&row);
                recognized = true;
            }
            _ => {}
        }
    }
    recognized
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor};

    #[test]
    fn reads_only_two_windows_even_when_a_line_spans_the_middle() {
        struct Count {
            file: Cursor<Vec<u8>>,
            bytes: usize,
        }
        impl Read for Count {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = self.file.read(buf)?;
                self.bytes += n;
                Ok(n)
            }
        }
        impl Seek for Count {
            fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
                self.file.seek(to)
            }
        }
        let mut bytes = br#"{"type":"session_start","id":"example"}
{"type":"message","message":{"role":"user","content":"start"},"timestamp":"2025-01-01T00:00:00Z"}
"#
        .to_vec();
        bytes.resize(8 * WINDOW as usize, b'x');
        bytes.extend_from_slice(br#"
{"type":"message","message":{"role":"assistant","content":"end"},"timestamp":"2025-01-02T00:00:00Z"}
{"type":"message","message":{"role":"user","content":"no","visibility":"hidden"},"timestamp":"2025-01-03T00:00:00Z"}"#);
        let len = bytes.len() as u64;
        let mut r = Count {
            file: Cursor::new(bytes),
            bytes: 0,
        };
        let h = probe(&mut r, len).unwrap().unwrap();
        assert_eq!(r.bytes, 2 * WINDOW as usize + 1);
        assert_eq!(h.id.as_deref(), Some("example"));
        assert_eq!(h.first_timestamp.as_deref(), Some("2025-01-01T00:00:00Z"));
        assert_eq!(h.last_timestamp.as_deref(), Some("2025-01-02T00:00:00Z"));
    }
}

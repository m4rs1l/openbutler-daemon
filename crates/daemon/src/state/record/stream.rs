//! The streaming whole-record reader.

use std::fs;
use std::io::{BufReader, Read};
use std::path::Path;

use openbutler_protocol::entry::SessionEntry;
use openbutler_protocol::session::SessionMeta;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

/// How much the streaming read takes from disk at a time.
const STREAM_BUFFER_BYTES: usize = 256 * 1024;

/// A reader that drops NUL bytes, the padding a write that stopped
/// mid-buffer leaves behind. It is the one repair the streaming path can do
/// without buffering the file, because it needs no lookahead.
struct NulStripReader<R: Read> {
    inner: R,
}

impl<R: Read> NulStripReader<R> {
    fn new(inner: R) -> Self {
        Self { inner }
    }
}

impl<R: Read> Read for NulStripReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let read = self.inner.read(buf)?;
            if read == 0 {
                return Ok(0);
            }
            let mut kept = 0usize;
            for index in 0..read {
                if buf[index] != 0 {
                    buf[kept] = buf[index];
                    kept += 1;
                }
            }
            if kept > 0 {
                return Ok(kept);
            }
        }
    }
}

/// Streams one record instead of materialising it: the header arrives
/// through `on_meta`, then every entry through `on_entry`, one at a time.
/// The conversation arrays are skipped without allocating, so a 130 MB
/// transcript is read with a flat footprint instead of 363 MB.
///
/// A record with a lone surrogate escape cannot be repaired here - the
/// repair needs the whole text - so it fails this path; the whole-record
/// read below, bounded by `FULL_READ_LIMIT_BYTES`, still handles those.
pub fn stream_session_record<F, G>(
    path: &Path,
    id: &str,
    on_meta: &mut F,
    on_entry: &mut G,
) -> Option<()>
where
    F: FnMut(&SessionMeta),
    G: FnMut(&SessionEntry),
{
    let file = fs::File::open(path).ok()?;
    // A record can be hundreds of megabytes; the default 8 KiB buffer turns
    // the stream into tens of thousands of small reads.
    let reader = NulStripReader::new(BufReader::with_capacity(STREAM_BUFFER_BYTES, file));
    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    RecordSeed {
        id,
        on_meta,
        on_entry,
    }
    .deserialize(&mut deserializer)
    .ok()?;
    deserializer.end().ok()?;
    Some(())
}

struct RecordSeed<'a, F, G> {
    id: &'a str,
    on_meta: &'a mut F,
    on_entry: &'a mut G,
}

impl<'de, F, G> DeserializeSeed<'de> for RecordSeed<'_, F, G>
where
    F: FnMut(&SessionMeta),
    G: FnMut(&SessionEntry),
{
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(self)
    }
}

impl<'de, F, G> Visitor<'de> for RecordSeed<'_, F, G>
where
    F: FnMut(&SessionMeta),
    G: FnMut(&SessionEntry),
{
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a session record")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut fields = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "entries" => map.next_value_seed(EntriesSeed {
                    on_entry: self.on_entry,
                })?,
                // The conversation and its archive are the model-facing
                // payload: the index never reads them, so they are skipped
                // without building a value.
                "conversation" | "conversationArchive" => {
                    map.next_value::<IgnoredAny>()?;
                }
                _ => {
                    fields.insert(key, map.next_value::<Value>()?);
                }
            }
        }
        let meta: SessionMeta =
            serde_json::from_value(Value::Object(fields)).map_err(de::Error::custom)?;
        if meta.id != self.id {
            return Err(de::Error::custom("the record belongs to another id"));
        }
        (self.on_meta)(&meta);
        Ok(())
    }
}

struct EntriesSeed<'a, G> {
    on_entry: &'a mut G,
}

impl<'de, G> DeserializeSeed<'de> for EntriesSeed<'_, G>
where
    G: FnMut(&SessionEntry),
{
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, G> Visitor<'de> for EntriesSeed<'_, G>
where
    G: FnMut(&SessionEntry),
{
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a list of entries")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(entry) = seq.next_element::<SessionEntry>()? {
            (self.on_entry)(&entry);
        }
        Ok(())
    }
}

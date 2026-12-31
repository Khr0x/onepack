//! Stream the attachment directly into staging. The metadata allowance is
//! independent of the compressed package limit, even for unknown JSON fields.
use crate::{Error, filename, valid_name, valid_tag, version_key};
use base64::{engine::general_purpose::STANDARD, read::DecoderReader};
use std::{cell::Cell, collections::BTreeMap, io::Read, time::Instant};
use struson::reader::{JsonReader, JsonStreamReader, ReaderError};

const METADATA: u64 = 1 << 20;
pub fn body_limit(max: u64) -> u64 {
    max.div_ceil(3).saturating_mul(4).saturating_add(METADATA)
}

#[derive(Debug)]
pub struct Publication {
    pub version: String,
    pub tags: BTreeMap<String, String>,
}

impl From<ReaderError> for Error {
    fn from(_: ReaderError) -> Self {
        Self::Body
    }
}

// Cap reads outside the base64 string so a single enormous JSON key cannot
// allocate the entire request. The final position check accounts for read-ahead.
struct Bounded<'a, R> {
    input: R,
    budget: &'a Cell<u64>,
    deadline: Instant,
}
impl<R: Read> Read for Bounded<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if Instant::now() >= self.deadline {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        let remaining = self.budget.get();
        let max = buf.len().min(remaining as usize);
        let n = self.input.read(&mut buf[..max])?;
        self.budget.set(remaining - n as u64);
        Ok(n)
    }
}

fn read_data(
    json: &mut impl JsonReader,
    budget: &Cell<u64>,
    max: u64,
    write: &mut impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<(Option<u64>, u64), Error> {
    let start = json.current_position(false).data_pos.ok_or(Error::Body)?;
    let before = budget.replace(body_limit(max));
    let mut count = 0u64;
    {
        let mut reader = DecoderReader::new(json.next_string_reader()?, &STANDARD);
        let mut buf = [0u8; 8192];
        loop {
            let n = reader.read(&mut buf).map_err(|_| Error::Body)?;
            if n == 0 {
                break;
            }
            count += n as u64;
            if count > max {
                return Err(Error::TooLarge);
            }
            write(&buf[..n])?;
        }
    }
    let encoded = json.current_position(false).data_pos.ok_or(Error::Body)? - start;
    let consumed = body_limit(max) - budget.get();
    budget.set(before.saturating_add(encoded).saturating_sub(consumed));
    Ok((Some(count), encoded))
}

pub fn decode(
    input: impl Read,
    name: &str,
    max: u64,
    deadline: Instant,
    mut write: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<Publication, Error> {
    let budget = Cell::new(METADATA + 1);
    let mut json = JsonStreamReader::new(Bounded {
        input,
        budget: &budget,
        deadline,
    });
    let mut document_name = None;
    let mut version = None;
    let mut attachment = None;
    let mut tags = None;
    let mut encoded = 0;
    json.begin_object()?;
    while json.has_next()? {
        match json.next_name_owned()?.as_str() {
            "name" if document_name.is_none() => document_name = Some(json.next_string()?),
            "versions" if version.is_none() => {
                json.begin_object()?;
                let key = json.next_name_owned()?;
                if version_key(&key).is_none() {
                    return Err(Error::Body);
                }
                let (mut id, mut v) = (None, None);
                json.begin_object()?;
                while json.has_next()? {
                    match json.next_name_owned()?.as_str() {
                        "name" if id.is_none() => id = Some(json.next_string()?),
                        "version" if v.is_none() => v = Some(json.next_string()?),
                        "name" | "version" => return Err(Error::Body),
                        _ => json.skip_value()?,
                    }
                }
                json.end_object()?;
                json.end_object()?;
                if id.as_deref() != Some(name) || v.as_ref() != Some(&key) {
                    return Err(Error::Body);
                }
                version = Some(key);
            }
            "dist-tags" if tags.is_none() => {
                let mut targets = BTreeMap::new();
                json.begin_object()?;
                while json.has_next()? {
                    let tag = json.next_name_owned()?;
                    if !valid_tag(&tag) {
                        return Err(Error::InvalidTag);
                    }
                    let target = version_key(&json.next_string()?).ok_or(Error::Body)?;
                    if targets.insert(tag, target).is_some() {
                        return Err(Error::Body);
                    }
                }
                json.end_object()?;
                tags = Some(targets);
            }
            "_attachments" if attachment.is_none() => {
                json.begin_object()?;
                attachment = Some(json.next_name_owned()?);
                json.begin_object()?;
                let (mut mime, mut size, mut actual) = (None, None, None);
                while json.has_next()? {
                    match json.next_name_owned()?.as_str() {
                        "content_type" if mime.is_none() => mime = Some(json.next_string()?),
                        "length" if size.is_none() => size = Some(json.next_number_int::<u64>()?),
                        "data" if actual.is_none() => {
                            (actual, encoded) = read_data(&mut json, &budget, max, &mut write)?;
                        }
                        "data" | "content_type" | "length" => return Err(Error::Body),
                        _ => json.skip_value()?,
                    }
                }
                json.end_object()?;
                json.end_object()?;
                if mime.as_deref() != Some("application/octet-stream")
                    || actual.is_none()
                    || size.is_some() && actual != size
                {
                    return Err(Error::Body);
                }
            }
            "versions" | "dist-tags" | "_attachments" | "name" => return Err(Error::Body),
            _ => json.skip_value()?,
        }
    }
    json.end_object()?;
    if json.current_position(false).data_pos.unwrap() - encoded > METADATA || budget.get() == 0 {
        return Err(Error::Limit);
    }
    json.consume_trailing_whitespace()?;
    if budget.get() == 0 {
        return Err(Error::Limit);
    }
    let version = version.ok_or(Error::Body)?;
    let file = attachment.ok_or(Error::Body)?;
    if !valid_name(name)
        || document_name.as_deref() != Some(name)
        || (file != filename(name, &version) && file != format!("{name}-{version}.tgz"))
    {
        return Err(Error::Body);
    }
    Ok(Publication {
        version,
        tags: tags.unwrap_or_default(),
    })
}

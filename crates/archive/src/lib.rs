//! Read archives without extracting or interpreting package code.
use flate2::bufread::GzDecoder;
use std::{
    collections::HashSet,
    io::{self, BufReader, Read, Seek, SeekFrom},
    time::Instant,
};

#[derive(Debug)]
pub enum Error {
    Invalid,
    Path,
    Limit,
    Metadata,
}
impl From<io::Error> for Error {
    fn from(_: io::Error) -> Self {
        Self::Invalid
    }
}

/// Number of entries declared by the end of central directory record (EOCD, or EOCD64
/// in ZIP64). `None` if it is not found: the ZIP reader will return the error.
pub fn declared_entries<R: Read + Seek>(r: &mut R) -> std::io::Result<Option<u64>> {
    const EOCD: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const EOCD_LEN: u64 = 22;
    let len = r.seek(SeekFrom::End(0))?;
    // The EOCD is at the end, followed by a comment of up to 65535 bytes.
    let window = len.min(EOCD_LEN + u64::from(u16::MAX));
    r.seek(SeekFrom::Start(len - window))?;
    let mut tail = vec![0; window as usize];
    r.read_exact(&mut tail)?;
    r.rewind()?;

    let Some(pos) = (0..tail.len().saturating_sub(EOCD_LEN as usize - 1))
        .rev()
        .find(|&p| tail[p..p + 4] == EOCD)
    else {
        return Ok(None);
    };
    let entries = u16::from_le_bytes([tail[pos + 10], tail[pos + 11]]);
    if entries != u16::MAX {
        return Ok(Some(u64::from(entries)));
    }

    // ZIP64: the locator (20 bytes) precedes the EOCD and points to the EOCD64.
    const LOCATOR: [u8; 4] = [0x50, 0x4b, 0x06, 0x07];
    const EOCD64: [u8; 4] = [0x50, 0x4b, 0x06, 0x06];
    if pos < 20 || tail[pos - 20..pos - 16] != LOCATOR {
        return Ok(None);
    }
    let offset = u64::from_le_bytes(tail[pos - 12..pos - 4].try_into().expect("8 bytes"));
    if offset.saturating_add(40) > len {
        return Ok(None);
    }
    let mut record = [0; 40];
    r.seek(SeekFrom::Start(offset))?;
    r.read_exact(&mut record)?;
    r.rewind()?;
    if record[..4] != EOCD64 {
        return Ok(None);
    }
    Ok(Some(u64::from_le_bytes(
        record[32..40].try_into().expect("8 bytes"),
    )))
}

pub struct Inspection {
    pub max_bytes: u64,
    pub max_entries: usize,
    pub deadline: Instant,
}

const MANIFEST: u64 = 1 << 20;
struct Budget<R> {
    source: R,
    left: u64,
    deadline: Instant,
    exceeded: bool,
}
impl<R: Read> Read for Budget<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if Instant::now() >= self.deadline {
            self.exceeded = true;
            return Err(io::ErrorKind::TimedOut.into());
        }
        let n = self.source.read(buf)?;
        if n as u64 > self.left {
            self.exceeded = true;
            return Err(io::Error::other("expanded size"));
        }
        self.left -= n as u64;
        Ok(n)
    }
}
pub fn safe(path: &str) -> bool {
    path.split('/').all(|s| {
        let base = s.split('.').next().unwrap().trim_end().to_ascii_uppercase();
        let device = base
            .strip_prefix("COM")
            .or_else(|| base.strip_prefix("LPT"));
        !s.is_empty()
            && !s.ends_with(['.', ' '])
            && !s.contains([':', '\\'])
            && !s.chars().any(char::is_control)
            && !matches!(
                base.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            && !device.is_some_and(|d| {
                matches!(
                    d,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
    })
}

fn entries(
    input: &mut impl Read,
    max_entries: usize,
    root: &str,
    member: &str,
) -> Result<Vec<u8>, Error> {
    let mut archive = tar::Archive::new(input);
    let mut seen = HashSet::new();
    let mut manifest = None;
    let mut override_path = None;
    let mut count = 0;
    // Read extension headers explicitly to bound their allocations, and reject
    // sparse or size-changing extensions before consuming the following file.
    for entry in archive.entries()?.raw(true) {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        let size = entry.size();
        if kind.is_pax_local_extensions()
            || kind.is_pax_global_extensions()
            || kind.is_gnu_longname()
        {
            if size > MANIFEST {
                return Err(Error::Limit);
            }
            let mut data = Vec::new();
            entry.read_to_end(&mut data)?;
            if data.len() as u64 != size {
                return Err(Error::Invalid);
            }
            if kind.is_gnu_longname() {
                if override_path.is_some() {
                    return Err(Error::Path);
                }
                override_path = Some(
                    String::from_utf8(data)
                        .map_err(|_| Error::Path)?
                        .trim_end_matches('\0')
                        .to_owned(),
                );
            } else {
                for item in tar::PaxExtensions::new(&data) {
                    let item = item?;
                    match item.key().map_err(|_| Error::Path)? {
                        "path" if override_path.is_none() && !kind.is_pax_global_extensions() => {
                            override_path = Some(item.value().map_err(|_| Error::Path)?.to_owned())
                        }
                        "path" | "linkpath" | "size" | "SCHILY.filetype" => {
                            return Err(Error::Path);
                        }
                        k if k.starts_with("GNU.sparse") => return Err(Error::Path),
                        _ => {}
                    }
                }
            }
            continue;
        }
        count += 1;
        if count > max_entries {
            return Err(Error::Limit);
        }
        if !(kind.is_file() || kind.is_dir()) || kind.is_dir() && size != 0 {
            return Err(Error::Path);
        }
        let path = match override_path.take() {
            Some(p) => p,
            None => String::from_utf8(entry.path_bytes().into_owned()).map_err(|_| Error::Path)?,
        };
        let path = if kind.is_dir() {
            path.strip_suffix('/').unwrap_or(&path)
        } else {
            &path
        };
        if path.len() > 4096
            || !safe(path)
            || !(path.split_once('/').is_some_and(|(first, _)| first == root)
                || kind.is_dir() && path == root)
            || !seen.insert(path.to_lowercase())
        {
            return Err(Error::Path);
        }
        if path == member && kind.is_file() {
            if size > MANIFEST {
                return Err(Error::Metadata);
            }
            let mut data = Vec::new();
            entry.read_to_end(&mut data)?;
            if data.len() as u64 != size {
                return Err(Error::Invalid);
            }
            manifest = Some(data);
        } else if io::copy(&mut entry, &mut io::sink())? != size {
            return Err(Error::Invalid);
        }
    }
    if override_path.is_some() {
        return Err(Error::Invalid);
    }
    manifest.ok_or(Error::Invalid)
}

/// Validate a single gzip member and its tar tree. Return the original reader for digest finalization.
pub fn tar_manifest<R: Read>(
    input: R,
    root: &str,
    member: &str,
    limits: Inspection,
) -> Result<(R, Vec<u8>), Error> {
    let mut expanded = Budget {
        source: GzDecoder::new(BufReader::new(input)),
        left: limits.max_bytes,
        deadline: limits.deadline,
        exceeded: false,
    };
    let result = entries(&mut expanded, limits.max_entries, root, member);
    if expanded.exceeded {
        return Err(Error::Limit);
    }
    let manifest = result?;
    // Consume padding and the gzip trailer (including CRC), then require EOF
    // in the underlying buffered stream, even if gzip read ahead.
    let mut tail = [0; 8192];
    loop {
        match expanded.read(&mut tail) {
            Ok(0) => break,
            Ok(n) if tail[..n].iter().all(|b| *b == 0) => {}
            _ if expanded.exceeded => return Err(Error::Limit),
            _ => return Err(Error::Invalid),
        }
    }
    if Instant::now() >= limits.deadline {
        return Err(Error::Limit);
    }
    let mut raw = expanded.source.into_inner();
    if raw.read(&mut [0])? != 0 {
        return Err(Error::Invalid);
    }
    Ok((raw.into_inner(), manifest))
}

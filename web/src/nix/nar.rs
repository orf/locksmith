/// Minimal pure-Rust Nix ARchive (NAR) parser.
///
/// A NAR is a deterministic serialization of one Nix store path: 64-bit
/// little-endian length-prefixed byte strings padded to 8-byte boundaries.
use anyhow::{Result, bail};

const MAGIC: &str = "nix-archive-1";

#[derive(Debug)]
pub enum NarEntry<'a> {
    Directory {
        path: String,
    },
    Regular {
        path: String,
        executable: bool,
        data: &'a [u8],
    },
    Symlink {
        path: String,
        target: String,
    },
}

struct NarReader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> NarReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn u64(&mut self) -> Result<usize> {
        if self.offset + 8 > self.bytes.len() {
            bail!("Unexpected EOF in NAR at offset {}", self.offset);
        }
        let val = u64::from_le_bytes(self.bytes[self.offset..self.offset + 8].try_into()?);
        self.offset += 8;
        usize::try_from(val).map_err(|_| anyhow::anyhow!("NAR length overflow: {val}"))
    }

    fn blob(&mut self) -> Result<&'a [u8]> {
        let len = self.u64()?;
        let end = self
            .offset
            .checked_add(len)
            .ok_or_else(|| anyhow::anyhow!("NAR offset overflow"))?;
        if end > self.bytes.len() {
            bail!(
                "Truncated NAR blob: need {len} bytes at {}, only {} remain",
                self.offset,
                self.bytes.len() - self.offset
            );
        }
        let slice = &self.bytes[self.offset..end];
        let pad = (8 - (len % 8)) % 8;
        self.offset = end + pad;
        Ok(slice)
    }

    fn str(&mut self) -> Result<&'a str> {
        let b = self.blob()?;
        std::str::from_utf8(b).map_err(|e| anyhow::anyhow!("Invalid UTF-8 in NAR token: {e}"))
    }

    fn expect(&mut self, expected: &str) -> Result<()> {
        let got = self.str()?;
        if got != expected {
            bail!(
                "Invalid NAR: expected {expected:?}, got {got:?} at offset {}",
                self.offset
            );
        }
        Ok(())
    }
}

fn parse_node<'a>(
    reader: &mut NarReader<'a>,
    path: String,
    entries: &mut Vec<NarEntry<'a>>,
) -> Result<()> {
    reader.expect("(")?;
    reader.expect("type")?;
    match reader.str()? {
        "regular" => {
            let mut token = reader.str()?;
            let mut executable = false;
            if token == "executable" {
                executable = true;
                reader.expect("")?;
                token = reader.str()?;
            }
            if token != "contents" {
                bail!("Invalid NAR regular file: expected \"contents\", got {token:?}");
            }
            let data = reader.blob()?;
            entries.push(NarEntry::Regular {
                path,
                executable,
                data,
            });
            reader.expect(")")?;
        }
        "symlink" => {
            reader.expect("target")?;
            let target = reader.str()?.to_owned();
            entries.push(NarEntry::Symlink { path, target });
            reader.expect(")")?;
        }
        "directory" => {
            entries.push(NarEntry::Directory { path: path.clone() });
            loop {
                let token = reader.str()?;
                if token == ")" {
                    break;
                }
                if token != "entry" {
                    bail!("Invalid NAR directory: expected \"entry\" or \")\", got {token:?}");
                }
                reader.expect("(")?;
                reader.expect("name")?;
                let name = reader.str()?;
                reader.expect("node")?;
                let child_path = if path.is_empty() {
                    name.to_owned()
                } else {
                    format!("{path}/{name}")
                };
                parse_node(reader, child_path, entries)?;
                reader.expect(")")?;
            }
        }
        other => bail!("Invalid NAR: unknown node type {other:?}"),
    }
    Ok(())
}

pub fn parse_nar(bytes: &[u8]) -> Result<Vec<NarEntry<'_>>> {
    let mut reader = NarReader::new(bytes);
    reader.expect(MAGIC)?;
    let mut entries = Vec::new();
    parse_node(&mut reader, String::new(), &mut entries)?;
    Ok(entries)
}

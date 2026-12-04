use crate::fairplay::Key;
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    ops::Range,
};

#[derive(Clone, Copy)]
struct Atom {
    start: u64,
    body: u64,
    end: u64,
    kind: [u8; 4],
}

struct Sample {
    start: u64,
    size: u32,
    description: u32,
}

pub struct Plan {
    edits: Vec<(u64, [u8; 4])>,
    samples: Vec<Sample>,
    descriptions: BTreeSet<u32>,
}

impl Plan {
    pub fn read(file: &mut File) -> Result<Self> {
        let mut plan = Self {
            edits: Vec::new(),
            samples: Vec::new(),
            descriptions: BTreeSet::new(),
        };
        let root = 0..file.metadata()?.len();
        let atoms = atoms(file, root)?;
        let moov = one(&atoms, b"moov")?;
        let movie = atoms_in(file, moov)?;
        for child in &movie {
            plan.hide_encryption_box(file, *child)?;
        }
        let track = one(&movie, b"trak")?;
        let media = child(file, track, b"mdia")?;
        let minf = child(file, media, b"minf")?;
        let stbl = child(file, minf, b"stbl")?;
        let descriptions = plan.prepare_init(file, stbl)?;
        let mvex = child(file, moov, b"mvex")?;
        let trex = child(file, mvex, b"trex")?;
        let mut defaults = Reader::at(file, trex.body + 4..trex.end);
        let track_id = defaults.u32()?;
        let default_description = defaults.u32()?;
        defaults.u32()?; // sample duration
        let default_size = defaults.u32()?;

        for (i, atom) in atoms.iter().enumerate() {
            if &atom.kind != b"moof" {
                plan.hide_encryption_box(file, *atom)?;
                continue;
            }
            let next = atoms[i + 1..]
                .iter()
                .find(|candidate| matches!(&candidate.kind, b"moof" | b"mdat"))
                .filter(|candidate| &candidate.kind == b"mdat")
                .context("missing mdat for MP4 fragment")?;
            let fragment = atoms_in(file, *atom)?;
            let traf = one(&fragment, b"traf")?;
            let children = atoms_in(file, traf)?;
            let tfhd = one(&children, b"tfhd")?;
            let mut header = Reader::at(file, tfhd.body..tfhd.end);
            let flags = header.u32()?;
            ensure!(header.u32()? == track_id, "unexpected fragment track");
            let base = if flags & 1 != 0 {
                header.u64()?
            } else {
                atom.start
            };
            let description = if flags & 2 != 0 {
                header.u32()?
            } else {
                default_description
            };
            ensure!(
                (1..=descriptions).contains(&description),
                "invalid sample description index"
            );
            if flags & 8 != 0 {
                header.u32()?;
            }
            let size = if flags & 16 != 0 {
                header.u32()?
            } else {
                default_size
            };
            let mut start = next.body;
            let mut has_run = false;
            let first_sample = plan.samples.len();
            for child in &children {
                if &child.kind != b"trun" {
                    plan.hide_encryption_box(file, *child)?;
                    continue;
                }
                has_run = true;
                let mut run = Reader::at(file, child.body..child.end);
                let flags = run.u32()?;
                let count = u64::from(run.u32()?);
                ensure!(
                    count <= (next.end - next.body) && count <= 1_000_000,
                    "invalid sample count"
                );
                if flags & 1 != 0 {
                    let offset = i64::from(run.u32()? as i32);
                    let offset = base
                        .checked_add_signed(offset)
                        .context("sample offset overflow")?;
                    ensure!(offset >= start, "overlapping or unordered sample ranges");
                    start = offset;
                }
                if flags & 4 != 0 {
                    run.u32()?;
                }
                for _ in 0..count {
                    if flags & 0x100 != 0 {
                        run.u32()?;
                    }
                    let size = if flags & 0x200 != 0 { run.u32()? } else { size };
                    if flags & 0x400 != 0 {
                        run.u32()?;
                    }
                    if flags & 0x800 != 0 {
                        run.u32()?;
                    }
                    let end = start
                        .checked_add(u64::from(size))
                        .context("sample range overflow")?;
                    ensure!(
                        size != 0 && size <= 16 << 20 && end <= next.end,
                        "invalid MP4 sample range"
                    );
                    plan.samples.push(Sample {
                        start,
                        size,
                        description,
                    });
                    start = end;
                }
            }
            ensure!(has_run, "MP4 fragment has no sample run");
            if plan.samples.len() > first_sample {
                plan.descriptions.insert(description);
            }
            for child in fragment {
                plan.hide_encryption_box(file, child)?;
            }
        }
        ensure!(
            !plan.samples.is_empty(),
            "encrypted MP4 has no audio samples"
        );
        Ok(plan)
    }

    fn prepare_init(&mut self, file: &mut File, stbl: Atom) -> Result<u32> {
        let children = atoms_in(file, stbl)?;
        let stsd = one(&children, b"stsd")?;
        let count = Reader::at(file, stsd.body + 4..stsd.end).u32()?;
        let entries = atoms(file, stsd.body + 8..stsd.end)?;
        ensure!(
            count > 0 && entries.len() == count as usize,
            "invalid sample descriptions"
        );
        let mut encrypted = false;
        for entry in entries {
            if &entry.kind != b"enca" {
                continue;
            }
            encrypted = true;
            let version = Reader::at(file, entry.body + 8..entry.end).u16()?;
            let header = match version {
                0 => 28,
                1 => 44,
                2 => 64,
                _ => anyhow::bail!("unsupported audio sample entry version"),
            };
            let boxes = atoms(file, entry.body + header..entry.end)?;
            let sinf = one(&boxes, b"sinf")?;
            let protection = atoms_in(file, sinf)?;
            let frma = one(&protection, b"frma")?;
            let schm = one(&protection, b"schm")?;
            let codec = Reader::at(file, frma.body..frma.end).bytes()?;
            let scheme: [u8; 4] = Reader::at(file, schm.body + 4..schm.end).bytes()?;
            ensure!(&scheme == b"cbcs", "unsupported MP4 protection scheme");
            ensure!(
                matches!(&codec, b"alac" | b"mp4a"),
                "unsupported protected audio codec"
            );
            self.edits.push((entry.start + 4, codec));
            self.edits.push((sinf.start + 4, *b"free"));
        }
        ensure!(
            encrypted,
            "FairPlay playlist has no protected audio sample entry"
        );
        for child in children {
            self.hide_encryption_box(file, child)?;
        }
        Ok(count)
    }

    fn hide_encryption_box(&mut self, file: &mut File, atom: Atom) -> Result<()> {
        let hide = match &atom.kind {
            b"senc" | b"saiz" | b"saio" | b"pssh" => true,
            b"sbgp" | b"sgpd" => {
                let group: [u8; 4] = Reader::at(file, atom.body + 4..atom.end).bytes()?;
                matches!(&group, b"seig" | b"seam")
            }
            _ => false,
        };
        if hide {
            // Retain the space so trun offsets and segment indexes stay valid.
            self.edits.push((atom.start + 4, *b"free"));
        }
        Ok(())
    }

    pub fn descriptions(&self) -> impl Iterator<Item = u32> + '_ {
        self.descriptions.iter().copied()
    }

    pub fn decrypt(
        self,
        file: &mut File,
        keys: &std::collections::HashMap<u32, Key>,
    ) -> Result<()> {
        let mut buffer = Vec::new();
        for sample in self.samples {
            let key = keys
                .get(&sample.description)
                .context("missing fragment key")?;
            buffer.resize(sample.size as usize, 0);
            file.seek(SeekFrom::Start(sample.start))?;
            file.read_exact(&mut buffer)?;
            key.decrypt(&mut buffer);
            file.seek(SeekFrom::Start(sample.start))?;
            file.write_all(&buffer)?;
        }
        for (offset, kind) in self.edits {
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(&kind)?;
        }
        Ok(())
    }
}

fn one(atoms: &[Atom], kind: &[u8; 4]) -> Result<Atom> {
    let mut matching = atoms.iter().filter(|atom| &atom.kind == kind);
    let label = String::from_utf8_lossy(kind);
    let atom = matching
        .next()
        .with_context(|| format!("missing MP4 box {label}"))?;
    ensure!(
        matching.next().is_none(),
        "found multiple MP4 boxes {label}"
    );
    Ok(*atom)
}

fn child(file: &mut File, atom: Atom, kind: &[u8; 4]) -> Result<Atom> {
    one(&atoms_in(file, atom)?, kind)
}

fn atoms_in(file: &mut File, atom: Atom) -> Result<Vec<Atom>> {
    atoms(file, atom.body..atom.end)
}

fn atoms(file: &mut File, range: Range<u64>) -> Result<Vec<Atom>> {
    ensure!(range.start <= range.end, "truncated MP4 box");
    let mut list = Vec::new();
    let mut start = range.start;
    while start < range.end {
        let mut reader = Reader::at(file, start..range.end);
        let length = u64::from(reader.u32()?);
        let kind = reader.bytes()?;
        let size = match length {
            0 => range.end - start,
            1 => reader.u64()?,
            n => n,
        };
        let end = start.checked_add(size).context("MP4 box size overflow")?;
        let body = reader.position;
        ensure!(body <= end && end <= range.end, "invalid MP4 box size");
        list.push(Atom {
            start,
            body,
            end,
            kind,
        });
        start = end;
    }
    Ok(list)
}

struct Reader<'a> {
    file: &'a mut File,
    position: u64,
    end: u64,
    positioned: bool,
}

impl<'a> Reader<'a> {
    fn at(file: &'a mut File, range: Range<u64>) -> Self {
        Self {
            file,
            position: range.start,
            end: range.end,
            positioned: false,
        }
    }

    fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        ensure!(
            self.end.saturating_sub(self.position) >= N as u64,
            "truncated MP4 box"
        );
        if !self.positioned {
            self.file.seek(SeekFrom::Start(self.position))?;
            self.positioned = true;
        }
        let mut data = [0; N];
        self.file.read_exact(&mut data)?;
        self.position += N as u64;
        Ok(data)
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.bytes()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.bytes()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.bytes()?))
    }
}

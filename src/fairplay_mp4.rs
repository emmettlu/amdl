use crate::fairplay::Key;
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    num::{NonZeroU8, NonZeroU32},
    ops::Range,
};

const MAX_SAMPLE_SIZE: u32 = 16 << 20;
const BATCH_SIZE: usize = 1 << 20;

#[derive(Clone, Copy)]
struct Atom {
    start: u64,
    end: u64,
    kind: [u8; 4],
    header: NonZeroU8,
}

impl Atom {
    fn body(self) -> u64 {
        self.start + u64::from(self.header.get())
    }
}

enum Sizes {
    Fixed { count: usize, size: NonZeroU32 },
    Variable(Vec<NonZeroU32>),
}

impl Sizes {
    fn len(&self) -> usize {
        match self {
            Self::Fixed { count, .. } => *count,
            Self::Variable(sizes) => sizes.len(),
        }
    }

    fn get(&self, index: usize) -> usize {
        match self {
            Self::Fixed { size, .. } => size.get() as usize,
            Self::Variable(sizes) => sizes[index].get() as usize,
        }
    }
}

struct Run {
    start: u64,
    description: NonZeroU32,
    sizes: Sizes,
}

pub struct Plan {
    edits: Vec<(u64, [u8; 4])>,
    runs: Vec<Run>,
    descriptions: BTreeSet<NonZeroU32>,
}

impl Plan {
    pub fn read(file: &mut File) -> Result<Self> {
        let mut plan = Self {
            edits: Vec::new(),
            runs: Vec::new(),
            descriptions: BTreeSet::new(),
        };
        let root = 0..file.metadata()?.len();
        let atoms = atoms(file, root)?.collect::<Result<Vec<_>>>()?;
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
        let mvex = one(&movie, b"mvex")?;
        let trex = child(file, mvex, b"trex")?;
        let mut defaults = Reader::at(file, trex.body() + 4..trex.end);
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
            let mut header = Reader::at(file, tfhd.body()..tfhd.end);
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
            let description = NonZeroU32::new(description)
                .filter(|index| index.get() <= descriptions)
                .context("invalid sample description index")?;
            if flags & 8 != 0 {
                header.skip(4)?;
            }
            let default_size = if flags & 16 != 0 {
                header.u32()?
            } else {
                default_size
            };
            let mut start = next.body();
            let mut has_run = false;
            for child in &children {
                if &child.kind != b"trun" {
                    plan.hide_encryption_box(file, *child)?;
                    continue;
                }
                has_run = true;
                let mut run = Reader::at(file, child.body()..child.end);
                let flags = run.u32()?;
                let count = run.u32()? as usize;
                ensure!(
                    count as u64 <= next.end - next.body() && count <= 1_000_000,
                    "invalid sample count"
                );
                if flags & 1 != 0 {
                    let offset = base
                        .checked_add_signed(i64::from(run.u32()? as i32))
                        .context("sample offset overflow")?;
                    ensure!(offset >= start, "overlapping or unordered sample ranges");
                    start = offset;
                }
                if flags & 4 != 0 {
                    run.skip(4)?;
                }
                let stride = (flags & 0xf00).count_ones() as usize * 4;
                let table_len = count * stride;
                run.check(table_len)?;
                if count == 0 {
                    continue;
                }
                let (sizes, length) = if flags & 0x200 == 0 {
                    let size = sample_size(default_size)?;
                    (
                        Sizes::Fixed { count, size },
                        count as u64 * u64::from(size.get()),
                    )
                } else {
                    let mut table = vec![0; table_len];
                    run.read(&mut table)?;
                    let size_offset = usize::from(flags & 0x100 != 0) * 4;
                    let mut lengths = Vec::with_capacity(count);
                    let mut length = 0;
                    for row in table.chunks_exact(stride) {
                        let size =
                            sample_size(u32::from_be_bytes(row[size_offset..][..4].try_into()?))?;
                        length += u64::from(size.get());
                        lengths.push(size);
                    }
                    (Sizes::Variable(lengths), length)
                };
                let end = start.checked_add(length).context("sample range overflow")?;
                ensure!(end <= next.end, "invalid MP4 sample range");
                plan.runs.push(Run {
                    start,
                    description,
                    sizes,
                });
                plan.descriptions.insert(description);
                start = end;
            }
            ensure!(has_run, "MP4 fragment has no sample run");
            for child in fragment {
                plan.hide_encryption_box(file, child)?;
            }
        }
        ensure!(!plan.runs.is_empty(), "encrypted MP4 has no audio samples");
        Ok(plan)
    }

    fn prepare_init(&mut self, file: &mut File, stbl: Atom) -> Result<u32> {
        let children = atoms_in(file, stbl)?;
        let stsd = one(&children, b"stsd")?;
        let count = Reader::at(file, stsd.body() + 4..stsd.end).u32()?;
        let entries = atoms(file, stsd.body() + 8..stsd.end)?.collect::<Result<Vec<_>>>()?;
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
            let version = Reader::at(file, entry.body() + 8..entry.end).u16()?;
            let header = match version {
                0 => 28,
                1 => 44,
                2 => 64,
                _ => anyhow::bail!("unsupported audio sample entry version"),
            };
            let boxes =
                atoms(file, entry.body() + header..entry.end)?.collect::<Result<Vec<_>>>()?;
            let sinf = one(&boxes, b"sinf")?;
            let protection = atoms_in(file, sinf)?;
            let frma = one(&protection, b"frma")?;
            let schm = one(&protection, b"schm")?;
            let codec = Reader::at(file, frma.body()..frma.end).bytes()?;
            let scheme: [u8; 4] = Reader::at(file, schm.body() + 4..schm.end).bytes()?;
            ensure!(&scheme == b"cbcs", "unsupported MP4 protection scheme");
            ensure!(
                matches!(&codec, b"alac" | b"mp4a" | b"ec-3" | b"ac-3"),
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
                let group: [u8; 4] = Reader::at(file, atom.body() + 4..atom.end).bytes()?;
                matches!(&group, b"seig" | b"seam")
            }
            _ => false,
        };
        if hide {
            self.edits.push((atom.start + 4, *b"free"));
        }
        Ok(())
    }

    pub fn descriptions(&self) -> impl Iterator<Item = NonZeroU32> + '_ {
        self.descriptions.iter().copied()
    }

    pub fn decrypt(self, file: &mut File, keys: &HashMap<NonZeroU32, Key>) -> Result<()> {
        let mut buffer = Vec::new();
        for Run {
            mut start,
            description,
            sizes,
        } in self.runs
        {
            let key = keys.get(&description).context("missing fragment key")?;
            let mut index = 0;
            while index < sizes.len() {
                let first = index;
                let mut length = sizes.get(index);
                index += 1;
                while index < sizes.len() && length + sizes.get(index) <= BATCH_SIZE {
                    length += sizes.get(index);
                    index += 1;
                }
                if buffer.len() < length {
                    buffer.resize(length, 0);
                }
                let bytes = &mut buffer[..length];
                file.seek(SeekFrom::Start(start))?;
                file.read_exact(bytes)?;
                let mut remaining = &mut *bytes;
                for sample in first..index {
                    let (current, tail) = remaining.split_at_mut(sizes.get(sample));
                    key.decrypt(current);
                    remaining = tail;
                }
                file.seek(SeekFrom::Start(start))?;
                file.write_all(bytes)?;
                start += length as u64;
            }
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

fn sample_size(size: u32) -> Result<NonZeroU32> {
    NonZeroU32::new(size)
        .filter(|size| size.get() <= MAX_SAMPLE_SIZE)
        .context("invalid MP4 sample range")
}

fn child(file: &mut File, atom: Atom, kind: &[u8; 4]) -> Result<Atom> {
    let mut found = None;
    let label = String::from_utf8_lossy(kind);
    for child in atoms(file, atom.body()..atom.end)? {
        let child = child?;
        if &child.kind == kind {
            ensure!(
                found.replace(child).is_none(),
                "found multiple MP4 boxes {label}"
            );
        }
    }
    found.with_context(|| format!("missing MP4 box {label}"))
}

fn atoms_in(file: &mut File, atom: Atom) -> Result<Vec<Atom>> {
    atoms(file, atom.body()..atom.end)?.collect()
}

fn atoms(file: &mut File, range: Range<u64>) -> Result<impl Iterator<Item = Result<Atom>>> {
    let Range { mut start, end } = range;
    ensure!(start <= end, "truncated MP4 box");
    Ok(std::iter::from_fn(move || {
        if start == end {
            return None;
        }
        let result = (|| {
            let mut reader = Reader::at(file, start..end);
            let bytes = reader.bytes::<8>()?;
            let length = u32::from_be_bytes(bytes[..4].try_into()?);
            let (size, header) = match length {
                0 => (end - start, 8),
                1 => (reader.u64()?, 16),
                n => (u64::from(n), 8),
            };
            let box_end = start.checked_add(size).context("MP4 box size overflow")?;
            ensure!(
                reader.position <= box_end && box_end <= end,
                "invalid MP4 box size"
            );
            Ok(Atom {
                start,
                end: box_end,
                kind: bytes[4..].try_into()?,
                header: NonZeroU8::new(header).unwrap(),
            })
        })();
        start = result.as_ref().map_or(end, |atom| atom.end);
        Some(result)
    }))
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

    fn check(&self, count: usize) -> Result<()> {
        ensure!(
            self.end.saturating_sub(self.position) >= count as u64,
            "truncated MP4 box"
        );
        Ok(())
    }

    fn skip(&mut self, count: usize) -> Result<()> {
        self.check(count)?;
        self.position += count as u64;
        self.positioned = false;
        Ok(())
    }

    fn read(&mut self, data: &mut [u8]) -> Result<()> {
        self.check(data.len())?;
        if !self.positioned {
            self.file.seek(SeekFrom::Start(self.position))?;
            self.positioned = true;
        }
        self.file.read_exact(data)?;
        self.position += data.len() as u64;
        Ok(())
    }

    fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut data = [0; N];
        self.read(&mut data)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempfile;

    fn atom(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        [
            ((data.len() + 8) as u32).to_be_bytes().as_slice(),
            kind,
            data,
        ]
        .concat()
    }

    fn numbers(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_be_bytes()).collect()
    }

    #[test]
    fn reads_fixed_and_variable_runs_and_preserves_the_gap() -> Result<()> {
        for codec in [b"alac", b"ec-3", b"ac-3"] {
            check_sample_runs(codec)?;
        }
        Ok(())
    }

    fn check_sample_runs(codec: &[u8; 4]) -> Result<()> {
        let protection = [atom(b"frma", codec), atom(b"schm", b"\0\0\0\0cbcs")].concat();
        let entry = [[0; 28].as_slice(), &atom(b"sinf", &protection)].concat();
        let stsd = atom(b"stsd", &[numbers(&[0, 1]), atom(b"enca", &entry)].concat());
        let mut track = stsd;
        for kind in [b"stbl", b"minf", b"mdia", b"trak"] {
            track = atom(kind, &track);
        }
        let defaults = atom(b"mvex", &atom(b"trex", &numbers(&[0, 1, 1, 0, 4, 0])));
        let movie = atom(b"moov", &[track, defaults].concat());
        let fragment = |offset| {
            atom(
                b"moof",
                &atom(
                    b"traf",
                    &[
                        atom(b"tfhd", &numbers(&[0, 1])),
                        atom(b"trun", &numbers(&[0, 2])),
                        atom(
                            b"trun",
                            &numbers(&[0xf05, 2, offset, 0, 7, 3, 0, 0, 7, 5, 0, 0]),
                        ),
                    ]
                    .concat(),
                ),
            )
        };
        let media = b"12345678gapabcABCDE";
        let fragment = fragment(fragment(0).len() as u32 + 16 + 11);
        let mut file = tempfile()?;
        for bytes in [
            &movie[..],
            &fragment,
            &numbers(&[1]),
            b"mdat",
            &(16 + media.len() as u64).to_be_bytes(),
            media,
        ] {
            file.write_all(bytes)?;
        }
        let plan = Plan::read(&mut file)?;
        assert_eq!(plan.runs.len(), 2);
        assert!(matches!(plan.runs[0].sizes, Sizes::Fixed { count: 2, .. }));
        assert_eq!(plan.runs[1].start - plan.runs[0].start, 11);
        assert_eq!(plan.runs[1].sizes.get(0), 3);
        assert_eq!(plan.runs[1].sizes.get(1), 5);
        let json = r#"{"arch":"aes128cbc","key":"AAAAAAAAAAAAAAAAAAAAAA==","iv":"AAAAAAAAAAAAAAAAAAAAAA=="}"#;
        let key = Key::parse(&sonic_rs::from_str(json)?)?;
        let keys = HashMap::from([(NonZeroU32::MIN, key)]);
        plan.decrypt(&mut file, &keys)?;
        file.rewind()?;
        let mut result = Vec::new();
        file.read_to_end(&mut result)?;
        assert!(result.windows(4).any(|kind| kind == codec));
        assert!(result.ends_with(media));
        Ok(())
    }
}

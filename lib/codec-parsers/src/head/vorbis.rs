//! The Vorbis setup header (Vorbis I section 4.2.4).

const CODEBOOK_SYNC: u32 = 0x56_4342;
const MAX_ENTRIES: u32 = 1 << 16;
const MAX_PARTITIONS: u32 = 65_535;
const MAX_FLOOR1_VALUES: usize = 2 + 31 * 8;

/// Whether a decoder takes this setup header.
pub(super) fn setup_whole(setup: &[u8], channels: u8, long_block_exponent: u8) -> bool {
    let Some(body) = setup.strip_prefix(b"\x05vorbis") else {
        return false;
    };
    parse(&mut LsbBits { data: body, at: 0 }, u32::from(channels), long_block_exponent).is_some()
}

struct LsbBits<'a> {
    data: &'a [u8],
    at: usize,
}

impl LsbBits<'_> {
    fn read(&mut self, count: u32) -> Option<u32> {
        let mut value = 0u32;
        for shift in 0..count {
            let byte = *self.data.get(self.at / 8)?;
            value |= u32::from((byte >> (self.at % 8)) & 1) << shift;
            self.at += 1;
        }
        Some(value)
    }

    fn skip(&mut self, count: u64) -> Option<()> {
        let end = u64::try_from(self.at).ok()?.checked_add(count)?;
        if end > self.data.len() as u64 * 8 {
            return None;
        }
        self.at = usize::try_from(end).ok()?;
        Some(())
    }
}

fn below(index: u32, limit: u32) -> Option<()> {
    (index < limit).then_some(())
}

fn ilog(value: u32) -> u32 {
    u32::BITS - value.leading_zeros()
}

fn parse(bits: &mut LsbBits<'_>, channels: u32, long_block_exponent: u8) -> Option<()> {
    let codebooks = bits.read(8)? + 1;
    for _ in 0..codebooks {
        codebook(bits)?;
    }
    for _ in 0..bits.read(6)? + 1 {
        (bits.read(16)? == 0).then_some(())?;
    }
    let floors = bits.read(6)? + 1;
    for _ in 0..floors {
        floor(bits, codebooks, long_block_exponent)?;
    }
    let residues = bits.read(6)? + 1;
    for _ in 0..residues {
        residue(bits, codebooks)?;
    }
    let mappings = bits.read(6)? + 1;
    for _ in 0..mappings {
        mapping(bits, channels, floors, residues)?;
    }
    for _ in 0..bits.read(6)? + 1 {
        bits.read(1)?;
        if bits.read(16)? != 0 || bits.read(16)? != 0 {
            return None;
        }
        below(bits.read(8)?, mappings)?;
    }
    (bits.read(1)? == 1).then_some(())
}

struct Tree {
    exits: [u32; 33],
    used: u32,
}

impl Tree {
    fn add(&mut self, length: u32) -> Option<()> {
        let length = usize::try_from(length).ok().filter(|&length| (1..=32).contains(&length))?;
        self.used += 1;
        if self.used == 1 {
            for (level, exit) in self.exits[1..=length].iter_mut().enumerate() {
                *exit = 1 << level;
            }
            return Some(());
        }
        let level = (1..=length).rev().find(|&level| self.exits[level] != 0)?;
        let code = std::mem::take(&mut self.exits[level]);
        for (offset, exit) in self.exits[level + 1..=length].iter_mut().enumerate() {
            *exit = code.wrapping_add(1 << (level + offset));
        }
        Some(())
    }

    fn complete(&self) -> Option<()> {
        (self.used < 2 || self.exits[1..].iter().all(|&exit| exit == 0)).then_some(())
    }
}

fn codebook(bits: &mut LsbBits<'_>) -> Option<()> {
    (bits.read(24)? == CODEBOOK_SYNC).then_some(())?;
    let dimensions = bits.read(16)?;
    let entries = bits.read(24)?;
    if !(1..=16).contains(&dimensions) || entries > MAX_ENTRIES {
        return None;
    }
    let mut tree = Tree { exits: [0; 33], used: 0 };
    if bits.read(1)? == 0 {
        let sparse = bits.read(1)? == 1;
        for _ in 0..entries {
            if !sparse || bits.read(1)? == 1 {
                tree.add(bits.read(5)? + 1)?;
            }
        }
    } else {
        let mut entry = 0;
        let mut length = bits.read(5)? + 1;
        while entry < entries {
            let number = bits.read(ilog(entries - entry))?;
            entry += number;
            if entry > entries {
                return None;
            }
            for _ in 0..number {
                tree.add(length)?;
            }
            length += 1;
        }
    }
    match bits.read(4)? {
        0 => {}
        1 => {
            let minimum = bits.read(32)?;
            let delta = bits.read(32)?;
            if !(finite(minimum) && finite(delta)) {
                return None;
            }
            let value_bits = bits.read(4)? + 1;
            bits.read(1)?;
            bits.skip(u64::from(value_bits) * lookup1_values(entries, dimensions))?;
        }
        _ => return None,
    }
    tree.complete()
}

fn finite(packed: u32) -> bool {
    let mantissa = f64::from(packed & 0x1F_FFFF);
    let exponent = ((packed >> 21) & 0x3FF) as i32;
    ((mantissa * 2f64.powi(exponent - 788)) as f32).is_finite()
}

fn lookup1_values(entries: u32, dimensions: u32) -> u64 {
    if dimensions == 1 {
        return u64::from(entries);
    }
    let mut root = 0u64;
    while (root + 1).checked_pow(dimensions).is_some_and(|power| power <= u64::from(entries)) {
        root += 1;
    }
    root
}

fn floor(bits: &mut LsbBits<'_>, codebooks: u32, long_block_exponent: u8) -> Option<()> {
    match bits.read(16)? {
        0 => {
            let (order, rate, bark_map) = (bits.read(8)?, bits.read(16)?, bits.read(16)?);
            if order == 0 || rate == 0 || bark_map == 0 {
                return None;
            }
            bits.read(6 + 8)?;
            for _ in 0..bits.read(4)? + 1 {
                below(bits.read(8)?, codebooks)?;
            }
        }
        1 => floor1(bits, codebooks, long_block_exponent)?,
        _ => return None,
    }
    Some(())
}

fn floor1(bits: &mut LsbBits<'_>, codebooks: u32, long_block_exponent: u8) -> Option<()> {
    let partitions = bits.read(5)? as usize;
    let mut classes = [0u8; 31];
    for class in &mut classes[..partitions] {
        *class = bits.read(4)? as u8;
    }
    let class_count = classes[..partitions].iter().max().map_or(0, |&top| usize::from(top) + 1);
    let mut dimensions = [0u8; 16];
    for dimension in &mut dimensions[..class_count] {
        *dimension = bits.read(3)? as u8 + 1;
        let subclasses = bits.read(2)?;
        if subclasses != 0 {
            below(bits.read(8)?, codebooks)?;
        }
        for _ in 0..1 << subclasses {
            let book = bits.read(8)?;
            if book != 0 {
                below(book - 1, codebooks)?;
            }
        }
    }
    bits.read(2)?;
    let range_bits = bits.read(4)?;
    let range = 1u32 << range_bits;
    if (range_bits == 0 && partitions > 0) || range > (1u32 << long_block_exponent) / 2 {
        return None;
    }
    let mut xs = [0u32; MAX_FLOOR1_VALUES];
    xs[1] = range;
    let mut count = 2;
    for &class in &classes[..partitions] {
        for _ in 0..dimensions[usize::from(class)] {
            xs[count] = bits.read(range_bits)?;
            count += 1;
        }
    }
    let xs = &mut xs[..count];
    xs.sort_unstable();
    xs.windows(2).all(|pair| pair[0] != pair[1]).then_some(())
}

fn residue(bits: &mut LsbBits<'_>, codebooks: u32) -> Option<()> {
    if bits.read(16)? > 2 {
        return None;
    }
    let (begin, end, size) = (bits.read(24)?, bits.read(24)?, bits.read(24)? + 1);
    if begin > end || (end - begin) / size > MAX_PARTITIONS {
        return None;
    }
    let classifications = bits.read(6)? as usize + 1;
    below(bits.read(8)?, codebooks)?;
    let mut cascade = [0u32; 64];
    for passes in &mut cascade[..classifications] {
        let low = bits.read(3)?;
        let high = if bits.read(1)? == 1 { bits.read(5)? } else { 0 };
        *passes = high << 3 | low;
    }
    for &passes in &cascade[..classifications] {
        for stage in 0..8 {
            if passes & (1 << stage) != 0 {
                below(bits.read(8)?, codebooks)?;
            }
        }
    }
    Some(())
}

fn mapping(bits: &mut LsbBits<'_>, channels: u32, floors: u32, residues: u32) -> Option<()> {
    if bits.read(16)? != 0 {
        return None;
    }
    let submaps = if bits.read(1)? == 1 { bits.read(4)? + 1 } else { 1 };
    if bits.read(1)? == 1 {
        let steps = bits.read(8)? + 1;
        if channels < 2 {
            return None;
        }
        let width = ilog(channels - 1);
        for _ in 0..steps {
            below(bits.read(width)?, channels)?;
            below(bits.read(width)?, channels)?;
        }
    }
    if bits.read(2)? != 0 {
        return None;
    }
    if submaps > 1 {
        for _ in 0..channels {
            below(bits.read(4)?, submaps)?;
        }
    }
    for _ in 0..submaps {
        bits.read(8)?;
        below(bits.read(8)?, floors)?;
        below(bits.read(8)?, residues)?;
    }
    Some(())
}

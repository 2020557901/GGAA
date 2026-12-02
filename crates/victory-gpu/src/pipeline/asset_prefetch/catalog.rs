//! Exact recipes reported used by the title. File walks and shader reads belong to
//! the prefetch worker. A torn last record is ignored as in the regular pipeline book.
use super::super::{Shader, asset_shader, host::GraphicsState, known, make};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

const MAX_TEXT: u64 = 8 << 20;
const MAX_BOOK: u64 = 2 << 30;
const MAX_RECORDS: usize = 500_000;
const MAX_WANTED: usize = 100_000;
const MAX_STATE: usize = 64 << 10;
const MAX_RECIPE_BYTES: usize = 64 << 20;
const MAX_CONTAINER: usize = 16 << 20;
const MAX_VERIFIED_BYTES: usize = 128 << 20;

type Hash = [u8; 32];
// DXIL program kind for the stage tags of known::STAGES, in book order.
const PROGRAM_KIND: [u16; 8] = [1, 0, 4, 3, 2, 5, 14, 13];

fn same_stage(bytes: &[u8], tag: u8) -> bool {
    use victory_shader::{Container, FourCC};
    let Ok(container) = Container::parse(bytes) else {
        return false;
    };
    let Some(part) = container
        .part(FourCC::DXIL)
        .or_else(|| container.part(FourCC::ACCC))
    else {
        return false;
    };
    part.data
        .get(2..4)
        .is_some_and(|kind| kind == PROGRAM_KIND[usize::from(tag)].to_le_bytes())
}

pub(super) struct Recipe {
    pub(super) key: String,
    pub(super) stages: Vec<Hash>,
    pub(super) slow_ms: u64,
    // Stage numbers in original order. Repeated stages and shared containers with
    // ambiguous stage identities are ineligible.
    tags: Vec<u8>,
    graphics: Vec<u8>,
}

pub(super) struct Catalog {
    pub(super) recipes: Vec<Recipe>,
    file: File,
    shaders: HashMap<Hash, (u8, u64, usize)>,
    verified: HashMap<Hash, Arc<Shader>>,
    verified_bytes: usize,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn list(path: &Path) -> io::Result<String> {
    let f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(e),
    };
    if f.metadata()?.len() > MAX_TEXT {
        return Err(invalid("oversize pipeline list"));
    }
    let mut out = String::new();
    f.take(MAX_TEXT + 1).read_to_string(&mut out)?;
    if out.len() as u64 > MAX_TEXT {
        return Err(invalid("oversize pipeline list"));
    }
    Ok(out)
}

fn book(path: &Path) -> io::Result<(BufReader<File>, u64)> {
    let file = File::open(path)?;
    let end = file.metadata()?.len();
    if end > MAX_BOOK {
        return Err(invalid("oversize pipeline book"));
    }
    Ok((BufReader::new(file), end))
}

fn id(text: &str) -> Option<[u8; 16]> {
    if text.len() != 32 || !text.is_ascii() {
        return None;
    }
    let mut out = [0; 16];
    for (i, n) in out.iter_mut().enumerate() {
        *n = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

fn key(bytes: [u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 15)] as char);
    }
    out
}

fn decode(key: String, data: &[u8], slow_ms: u64) -> Option<Recipe> {
    let (&count, rest) = data.split_first()?;
    if count == 0 || usize::from(count) > known::STAGES.len() {
        return None;
    }
    let (records, state) = rest.split_at_checked(usize::from(count) * 33)?;
    let (mut tags, mut stages) = (Vec::new(), Vec::new());
    for record in records.chunks_exact(33) {
        let tag = record[0];
        known::STAGES.get(usize::from(tag))?;
        let hash: Hash = record[1..].try_into().ok()?;
        if tags.contains(&tag) || stages.contains(&hash) {
            return None;
        }
        tags.push(tag);
        stages.push(hash);
    }
    let (&graphics, state) = state.split_first()?;
    match graphics {
        0 if tags.as_slice() == [5] && state.is_empty() => {}
        1 if !tags.contains(&5) && !state.is_empty() => {}
        _ => return None,
    }
    Some(Recipe {
        key,
        stages,
        slow_ms,
        tags,
        graphics: state.to_owned(),
    })
}

impl Catalog {
    pub(super) fn load(dir: &Path) -> io::Result<Self> {
        let mut wanted = HashMap::<[u8; 16], u64>::new();
        for key in list(&dir.join("early-pipelines.txt"))?
            .lines()
            .map(str::trim)
        {
            if let Some(id) = id(key) {
                wanted.entry(id).or_default();
            }
            if wanted.len() > MAX_WANTED {
                return Err(invalid("oversize used pipeline set"));
            }
        }
        for line in list(&dir.join("slow-pipelines.txt"))?.lines() {
            let mut fields = line.split_ascii_whitespace();
            if let Some(value) = fields
                .next()
                .and_then(id)
                .and_then(|id| wanted.get_mut(&id))
                && let Some(ms) = fields.next().and_then(|n| n.parse::<u64>().ok())
            {
                *value = (*value).max(ms);
            }
        }
        let (mut pipelines, end) = book(&dir.join("known-pipelines.bin"))?;
        let (mut pos, mut total) = (0u64, 0usize);
        let mut recipes = Vec::new();
        for _ in 0..MAX_RECORDS {
            if pos + 4 > end || wanted.is_empty() {
                break;
            }
            let mut len = [0; 4];
            pipelines.read_exact(&mut len)?;
            let len = u32::from_le_bytes(len) as usize;
            pos += 4 + len as u64;
            if pos > end {
                break;
            }
            if !(17..=MAX_STATE).contains(&len) {
                pipelines.seek_relative(len as i64)?;
                continue;
            }
            let mut id = [0; 16];
            pipelines.read_exact(&mut id)?;
            let rest = len - id.len();
            let Some(&ms) = wanted.get(&id) else {
                pipelines.seek_relative(rest as i64)?;
                continue;
            };
            if total + rest > MAX_RECIPE_BYTES {
                return Err(invalid("oversize used recipes"));
            }
            let mut bytes = vec![0; rest];
            pipelines.read_exact(&mut bytes)?;
            if let Some(recipe) = decode(key(id), &bytes, ms) {
                wanted.remove(&id);
                total += rest;
                recipes.push(recipe);
            }
        }
        let wanted_hashes: HashSet<Hash> = recipes
            .iter()
            .flat_map(|r| r.stages.iter().copied())
            .collect();
        let (mut file, end) = book(&dir.join("known-shaders.bin"))?;
        let mut shaders = HashMap::new();
        let mut pos = 0u64;
        for _ in 0..MAX_RECORDS {
            if pos + 37 > end {
                break;
            }
            let mut h = [0; 37];
            file.read_exact(&mut h)?;
            let len = u32::from_le_bytes(h[33..37].try_into().unwrap()) as usize;
            pos += 37;
            if pos + len as u64 > end {
                break;
            }
            let hash: Hash = h[1..33].try_into().unwrap();
            if (1..=MAX_CONTAINER).contains(&len) && wanted_hashes.contains(&hash) {
                let entry = shaders.entry(hash).or_insert((h[0], pos, len));
                if entry.0 != h[0] {
                    entry.0 = u8::MAX;
                }
            }
            file.seek_relative(len as i64)?;
            pos += len as u64;
        }
        recipes.retain(|r| {
            r.stages
                .iter()
                .zip(&r.tags)
                .all(|(h, t)| shaders.get(h).is_some_and(|s| s.0 == *t))
        });
        recipes.sort_unstable_by(|a, b| b.slow_ms.cmp(&a.slow_ms).then_with(|| a.key.cmp(&b.key)));
        Ok(Self {
            recipes,
            file: file.into_inner(),
            shaders,
            verified: HashMap::new(),
            verified_bytes: 0,
        })
    }

    pub(super) fn pending(&mut self, index: usize) -> Option<Arc<make::Pending>> {
        let recipe = self.recipes.get(index)?;
        let graphics = if recipe.graphics.is_empty() {
            None
        } else {
            let g = GraphicsState::get(&recipe.graphics)?;
            // The offline reader also accepts old prefixes. Here require the exact
            // canonical state including input layout, targets, masks, and samples.
            let mut encoded = Vec::new();
            g.put(&mut encoded);
            if encoded != recipe.graphics || g.targets.NumRenderTargets > 8 || g.inputs.len() > 32 {
                return None;
            }
            Some(Box::new(g))
        };
        let mut stages = Vec::with_capacity(recipe.stages.len());
        for (hash, tag) in recipe.stages.iter().zip(&recipe.tags) {
            let stage = known::STAGES[usize::from(*tag)];
            if let Some(shader) = self.verified.get(hash) {
                stages.push(shader.clone());
                continue;
            }
            let &(_, offset, size) = self.shaders.get(hash)?;
            if self.verified_bytes + size > MAX_VERIFIED_BYTES {
                return None;
            }
            self.file.seek(SeekFrom::Start(offset)).ok()?;
            let mut bytes = vec![0; size];
            self.file.read_exact(&mut bytes).ok()?;
            let actual = blake3::hash(&bytes);
            if actual.as_bytes() != hash || !same_stage(&bytes, *tag) {
                return None;
            }
            let shader = asset_shader(stage, actual, bytes);
            if shader.stage != stage {
                return None;
            }
            self.verified_bytes += size;
            self.verified.insert(*hash, shader.clone());
            stages.push(shader);
        }
        let pending = make::Pending::new(stages, graphics);
        (pending.key() == recipe.key).then(|| Arc::new(pending))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn sample(tag: u8, bytes: &[u8], graphics: bool) -> (String, Vec<u8>, Vec<u8>) {
        let mut dxbc = vec![0u8; 48];
        dxbc[..4].copy_from_slice(b"DXBC");
        dxbc[20..24].copy_from_slice(&1u32.to_le_bytes());
        dxbc[24..28].copy_from_slice(&((48 + bytes.len()) as u32).to_le_bytes());
        dxbc[28..32].copy_from_slice(&1u32.to_le_bytes());
        dxbc[32..36].copy_from_slice(&36u32.to_le_bytes());
        dxbc[36..40].copy_from_slice(b"DXIL");
        dxbc[40..44].copy_from_slice(&((4 + bytes.len()) as u32).to_le_bytes());
        dxbc[46..48].copy_from_slice(&PROGRAM_KIND[usize::from(tag)].to_le_bytes());
        dxbc.extend_from_slice(bytes);
        let bytes = &dxbc[..];
        let shader = super::super::super::shader(known::STAGES[usize::from(tag)], bytes);
        let g = graphics.then(|| {
            Box::new(GraphicsState {
                sample_mask: 23,
                depth_bounds: true,
                ..Default::default()
            })
        });
        let mut state = vec![u8::from(graphics)];
        if let Some(g) = g.as_ref() {
            g.put(&mut state);
        }
        let pending = make::Pending::new(vec![shader], g);
        let name = pending.key().to_string();
        let hash = *blake3::hash(bytes).as_bytes();
        let mut recipe = id(&name).unwrap().to_vec();
        recipe.extend([1, tag]);
        recipe.extend(hash);
        recipe.extend(state);
        let mut container = vec![tag];
        container.extend(hash);
        container.extend((bytes.len() as u32).to_le_bytes());
        container.extend(bytes);
        (name, recipe, container)
    }

    fn save(path: &Path, recipes: &[Vec<u8>], shaders: &[Vec<u8>]) {
        let mut book = Vec::new();
        for r in recipes {
            book.extend((r.len() as u32).to_le_bytes());
            book.extend(r);
        }
        // An interrupted append is ordinary and may coexist with good records.
        book.extend(300u32.to_le_bytes());
        book.extend([1, 2]);
        fs::write(path.join("known-pipelines.bin"), book).unwrap();
        fs::write(path.join("known-shaders.bin"), shaders.concat()).unwrap();
    }

    #[test]
    fn asset_prefetch_catalog_uses_only_used_and_retains_graphics_state() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let (a, graphics, vs) = sample(0, b"prefetch-test-vertex", true);
        assert!(same_stage(&vs[37..], 0) && !same_stage(&vs[37..], 1));
        let (b, compute, cs) = sample(5, b"prefetch-test-cs", false);
        let (c, unused, other) = sample(5, b"prefetch-test-unused", false);
        save(dir, &[compute, graphics, unused], &[vs, cs, other]);
        fs::write(dir.join("early-pipelines.txt"), format!("{a}\n{b}\n")).unwrap();
        fs::write(
            dir.join("slow-pipelines.txt"),
            format!("{a} 20\n{b} 3\n{c} 200\n"),
        )
        .unwrap();
        let mut catalog = Catalog::load(dir).unwrap();
        assert_eq!(catalog.recipes.len(), 2);
        assert_eq!(catalog.recipes[0].key, a);
        assert_eq!(catalog.recipes[0].slow_ms, 20);
        assert_eq!(catalog.pending(0).unwrap().key(), a);
        assert_eq!(catalog.pending(1).unwrap().key(), b);
        assert!(catalog.pending(2).is_none());
    }

    #[test]
    fn asset_prefetch_catalog_rejects_bad_hash_stage_key_and_trailing_state() {
        for change in [
            "shader bytes",
            "stage",
            "key",
            "trailing state",
            "short state",
            "truncated shader",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path();
            let (mut key, mut recipe, mut shader) = sample(0, b"prefetch-test-rejects", true);
            match change {
                "shader bytes" => *shader.last_mut().unwrap() ^= 1,
                "stage" => shader[0] = 1,
                "key" => {
                    recipe[0] ^= 1;
                    key = super::key(recipe[..16].try_into().unwrap());
                }
                "trailing state" => recipe.push(0),
                "short state" => {
                    recipe.pop();
                }
                _ => {
                    shader.pop();
                }
            }
            save(dir, &[recipe], &[shader]);
            fs::write(dir.join("early-pipelines.txt"), key).unwrap();
            let mut c = Catalog::load(dir).unwrap();
            assert!(c.pending(0).is_none(), "{change}");
        }
    }

    #[test]
    #[ignore = "requires a local cache; read-only, creates no GPU pipelines"]
    fn asset_prefetch_catalog_reads_real_recipes() {
        let dir = std::env::var_os("VICTORY_TEST_PIPELINE_DIR").unwrap();
        let mut c = Catalog::load(Path::new(&dir)).unwrap();
        let count = c.recipes.len();
        assert!(count > 0);
        let mut sample: Vec<_> = (0..count.min(32))
            .chain((0..count).step_by((count / 64).max(1)).take(64))
            .collect();
        sample.sort_unstable();
        sample.dedup();
        for &index in &sample {
            assert_eq!(c.pending(index).unwrap().key(), c.recipes[index].key);
        }
        eprintln!(
            "{count} used recipes with all stages indexed; {}/{} independently reconstructed with identical PSO key; {} unique shader containers, {} bytes verified",
            sample.len(),
            sample.len(),
            c.verified.len(),
            c.verified_bytes
        );
    }
}

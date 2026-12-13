use super::position::parse_segment_file_name;
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

const HASH_CHUNK: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub name: String,
    pub path: PathBuf,
    pub timeline: u32,
    pub start: u64,
    pub size_bytes: u64,
}

pub fn complete_segments(dir: &Path, segment_size: u64) -> Result<Vec<Segment>> {
    let mut segments = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((timeline, start)) = parse_segment_file_name(&name, segment_size) else {
            continue;
        };
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() || metadata.len() != segment_size {
            continue;
        }
        segments.push(Segment {
            name,
            path: entry.path(),
            timeline,
            start,
            size_bytes: metadata.len(),
        });
    }
    segments.sort_by_key(|segment| (segment.timeline, segment.start));
    Ok(segments)
}

pub async fn list_complete(dir: &Path, segment_size: u64) -> Result<Vec<Segment>> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || complete_segments(&dir, segment_size)).await?
}

pub fn contiguous_run(
    segments: &[Segment],
    cursor: Option<(u32, u64)>,
    segment_size: u64,
) -> Vec<Segment> {
    let first = match cursor {
        None => 0,
        Some((timeline, position)) => match segments
            .iter()
            .position(|segment| segment.timeline == timeline && segment.start == position)
        {
            Some(index) => index,
            None => return Vec::new(),
        },
    };
    let mut run: Vec<Segment> = Vec::new();
    for segment in segments.iter().skip(first) {
        if let Some(previous) = run.last()
            && (segment.timeline != previous.timeline
                || segment.start != previous.start + segment_size)
        {
            break;
        }
        run.push(segment.clone());
    }
    run
}

pub fn tail_segment(
    segments: &[Segment],
    timeline: u32,
    end: u64,
    segment_size: u64,
) -> Option<&Segment> {
    segments
        .iter()
        .find(|segment| segment.timeline == timeline && segment.start + segment_size == end)
}

pub async fn segment_hash(path: &Path) -> Result<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<String> {
        let mut file = File::open(&path)?;
        let mut hasher = Sha256::new();
        let mut chunk = vec![0; HASH_CHUNK];
        loop {
            match file.read(&mut chunk)? {
                0 => return Ok(hex::encode(hasher.finalize())),
                read => hasher.update(&chunk[..read]),
            }
        }
    })
    .await?
}

pub fn total_bytes(segments: &[Segment]) -> u64 {
    segments.iter().map(|segment| segment.size_bytes).sum()
}

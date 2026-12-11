//! Keeps a meeting's audio so the final transcript can listen to all of it
//! again once the meeting ends, and so it can be downloaded.
//!
//! Each capture (the microphone, the computer, or one restart of either)
//! writes one file in the meeting's folder:
//!
//! ```text
//! header: "PHXREC01" | u32 key length | protected key | 4-byte nonce prefix
//!         | u64 offset (samples between the meeting's start and this capture's)
//! chunk:  u32 length | AES-256-GCM(u64 first sample | 16-bit samples)
//! ```
//!
//! The key is random for every file and protected with Windows DPAPI for the
//! signed-in user, so the audio cannot be read on another account or PC.
//! Chunk `n` uses the nonce prefix followed by `n`, and the file header is the
//! additional data of every chunk. Audio is 16 kHz mono, muted spans silent.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use phorminx_assistant::ProtectedBytes;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};

pub const RATE: u64 = 16_000;
pub const EXTENSION: &str = "phxrec";
const MAGIC: &[u8; 8] = b"PHXREC01";
const TAG_LEN: usize = 16;
/// Ten minutes of audio; a commit is a few seconds.
const MAX_CHUNK_BYTES: usize = 8 + 2 * 10 * 60 * RATE as usize + TAG_LEN;
const MAX_PROTECTED_KEY: usize = 4096;
const FOLDER_PREFIX: &str = "rec-";

/// The folder that holds every meeting's recording folder.
pub fn recordings_dir(settings_dir: &Path) -> PathBuf {
    settings_dir.join("meeting-recordings")
}

/// A new, unguessable folder name such as `rec-1f0c…`.
pub fn new_folder_name() -> Result<String, String> {
    let mut bytes = [0_u8; 12];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "The recording could not be prepared.")?;
    Ok(format!(
        "{FOLDER_PREFIX}{}",
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}

fn valid_folder_name(name: &str) -> bool {
    name.strip_prefix(FOLDER_PREFIX).is_some_and(|rest| {
        !rest.is_empty() && rest.len() <= 64 && rest.chars().all(|c| c.is_ascii_hexdigit())
    })
}

/// A recording folder, refusing names this module did not make.
pub fn folder_path(settings_dir: &Path, name: &str) -> Option<PathBuf> {
    valid_folder_name(name).then(|| recordings_dir(settings_dir).join(name))
}

/// Where one capture of the meeting is written, and when the meeting began.
#[derive(Clone, Debug)]
pub struct RecordTo {
    pub folder: PathBuf,
    pub epoch: std::time::Instant,
}

impl RecordTo {
    /// `name` is `microphone`, `computer`, or either with a restart suffix.
    pub fn file(&self, name: &str) -> PathBuf {
        self.folder.join(format!("{name}.{EXTENSION}"))
    }
}

/// The recording files in `folder`, each with its source (`mic`, `system`).
pub fn files(folder: &Path) -> Vec<(&'static str, PathBuf)> {
    let Ok(entries) = fs::read_dir(folder) else {
        return vec![];
    };
    let mut files: Vec<(&'static str, PathBuf)> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == EXTENSION))
        .filter_map(|path| {
            let stem = path.file_stem()?.to_str()?.to_owned();
            let source = if stem.starts_with("microphone") {
                "mic"
            } else if stem.starts_with("computer") {
                "system"
            } else {
                return None;
            };
            Some((source, path))
        })
        .collect();
    files.sort_by(|a, b| a.1.cmp(&b.1));
    files
}

/// Deletes a recording folder this module made. Missing is fine.
pub fn delete_folder(settings_dir: &Path, name: &str) -> Result<(), String> {
    let Some(path) = folder_path(settings_dir, name) else {
        return Ok(());
    };
    match fs::remove_dir_all(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("The meeting recording could not be deleted.".into()),
    }
}

/// Deletes every recording folder whose name is not in `keep`.
pub fn sweep(settings_dir: &Path, keep: &HashSet<String>) {
    let Ok(entries) = fs::read_dir(recordings_dir(settings_dir)) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if valid_folder_name(&name) && !keep.contains(&name) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn cipher(key: &[u8]) -> Result<LessSafeKey, String> {
    UnboundKey::new(&AES_256_GCM, key)
        .map(LessSafeKey::new)
        .map_err(|_| "The recording key is invalid.".into())
}

fn nonce(prefix: [u8; 4], counter: u64) -> Nonce {
    let mut bytes = [0_u8; 12];
    bytes[..4].copy_from_slice(&prefix);
    bytes[4..].copy_from_slice(&counter.to_be_bytes());
    Nonce::assume_unique_for_key(bytes)
}

/// Appends one capture's committed audio, chunk by chunk.
pub struct RecordingWriter {
    file: BufWriter<File>,
    key: LessSafeKey,
    header: Vec<u8>,
    prefix: [u8; 4],
    counter: u64,
}

impl RecordingWriter {
    pub fn create(path: &Path, offset_samples: u64) -> Result<Self, String> {
        let random = SystemRandom::new();
        let mut key = zeroize::Zeroizing::new([0_u8; 32]);
        let mut prefix = [0_u8; 4];
        random
            .fill(key.as_mut())
            .and_then(|()| random.fill(&mut prefix))
            .map_err(|_| "The recording could not be prepared.")?;
        let protected = ProtectedBytes::protect_recording_key(key.as_ref())
            .map_err(|_| "The recording key could not be protected.")?;
        let mut header = Vec::with_capacity(64 + protected.ciphertext().len());
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&(protected.ciphertext().len() as u32).to_le_bytes());
        header.extend_from_slice(protected.ciphertext());
        header.extend_from_slice(&prefix);
        header.extend_from_slice(&offset_samples.to_le_bytes());
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|_| "The recording file could not be created.")?;
        let mut file = BufWriter::new(file);
        file.write_all(&header)
            .and_then(|()| file.flush())
            .map_err(|_| "The recording file could not be written.")?;
        Ok(Self {
            file,
            key: cipher(key.as_ref())?,
            header,
            prefix,
            counter: 0,
        })
    }

    /// Writes `samples` starting at `first_sample` of this capture.
    pub fn append(&mut self, first_sample: u64, samples: &[f32]) -> Result<(), String> {
        if samples.is_empty() {
            return Ok(());
        }
        let mut plain = Vec::with_capacity(8 + samples.len() * 2 + TAG_LEN);
        plain.extend_from_slice(&first_sample.to_le_bytes());
        for sample in samples {
            let value = (sample.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
            plain.extend_from_slice(&value.to_le_bytes());
        }
        if plain.len() + TAG_LEN > MAX_CHUNK_BYTES {
            return Err("A recording chunk was too long.".into());
        }
        self.key
            .seal_in_place_append_tag(
                nonce(self.prefix, self.counter),
                Aad::from(&self.header),
                &mut plain,
            )
            .map_err(|_| "The recording could not be encrypted.")?;
        self.counter += 1;
        self.file
            .write_all(&(plain.len() as u32).to_le_bytes())
            .and_then(|()| self.file.write_all(&plain))
            .and_then(|()| self.file.flush())
            .map_err(|_| "The recording file could not be written. Is the disk full?".into())
    }
}

/// Reads one capture's file back, chunk by chunk.
pub struct RecordingReader {
    file: BufReader<File>,
    key: LessSafeKey,
    header: Vec<u8>,
    prefix: [u8; 4],
    counter: u64,
    /// Samples between the meeting's start and this capture's.
    pub offset_samples: u64,
    /// The file's size, for an estimate of its length.
    pub bytes: u64,
}

impl RecordingReader {
    pub fn open(path: &Path) -> Result<Self, String> {
        let unreadable = || "The meeting recording could not be read.".to_owned();
        let mut file = File::open(path).map_err(|_| unreadable())?;
        let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut magic = [0_u8; 8];
        file.read_exact(&mut magic).map_err(|_| unreadable())?;
        if &magic != MAGIC {
            return Err(unreadable());
        }
        let mut length = [0_u8; 4];
        file.read_exact(&mut length).map_err(|_| unreadable())?;
        let length = u32::from_le_bytes(length) as usize;
        if length == 0 || length > MAX_PROTECTED_KEY {
            return Err(unreadable());
        }
        let mut protected = vec![0_u8; length];
        let mut prefix = [0_u8; 4];
        let mut offset = [0_u8; 8];
        file.read_exact(&mut protected)
            .and_then(|()| file.read_exact(&mut prefix))
            .and_then(|()| file.read_exact(&mut offset))
            .map_err(|_| unreadable())?;
        let mut header = Vec::with_capacity(24 + length);
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&(length as u32).to_le_bytes());
        header.extend_from_slice(&protected);
        header.extend_from_slice(&prefix);
        header.extend_from_slice(&offset);
        let key = ProtectedBytes::from_ciphertext(protected)
            .expose_recording_key()
            .map_err(|_| {
                "This recording was made on another Windows account and cannot be opened here."
                    .to_owned()
            })?;
        Ok(Self {
            file: BufReader::new(file),
            key: cipher(key.as_bytes())?,
            header,
            prefix,
            counter: 0,
            offset_samples: u64::from_le_bytes(offset),
            bytes,
        })
    }

    /// The next chunk: its first sample (in this capture) and its audio. A
    /// chunk cut short by a crash ends the file quietly.
    pub fn next_chunk(&mut self) -> Result<Option<(u64, Vec<i16>)>, String> {
        let mut length = [0_u8; 4];
        if self.file.read_exact(&mut length).is_err() {
            return Ok(None);
        }
        let length = u32::from_le_bytes(length) as usize;
        if !(8 + TAG_LEN..=MAX_CHUNK_BYTES).contains(&length) || (length - 8 - TAG_LEN) % 2 != 0 {
            return Err("The meeting recording is damaged.".into());
        }
        let mut sealed = vec![0_u8; length];
        if self.file.read_exact(&mut sealed).is_err() {
            return Ok(None);
        }
        let plain = self
            .key
            .open_in_place(
                nonce(self.prefix, self.counter),
                Aad::from(&self.header),
                &mut sealed,
            )
            .map_err(|_| "The meeting recording is damaged.")?;
        self.counter += 1;
        let first = u64::from_le_bytes(plain[..8].try_into().expect("eight bytes"));
        let samples = plain[8..]
            .chunks_exact(2)
            .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        Ok(Some((first, samples)))
    }

    /// About how many samples the file holds, for progress.
    pub fn estimated_samples(&self) -> u64 {
        self.bytes.saturating_sub(self.header.len() as u64) / 2
    }
}

/// Writes every capture in `folder`, mixed and aligned, as one 16-bit mono
/// WAV file at `target`.
pub fn export_wav(folder: &Path, target: &Path) -> Result<(), String> {
    let readers = files(folder)
        .into_iter()
        .map(|(_, path)| RecordingReader::open(&path))
        .collect::<Result<Vec<_>, _>>()?;
    if readers.is_empty() {
        return Err("This meeting has no kept recording.".into());
    }
    let write_failed = || "The audio file could not be written.".to_owned();
    let mut out = BufWriter::new(File::create(target).map_err(|_| write_failed())?);
    out.write_all(&wav_header(0)).map_err(|_| write_failed())?;
    // Each capture is decoded in turn into a bounded window that slides
    // forward; captures overlap in time, so samples are summed.
    let mut streams: Vec<Stream> = readers.into_iter().map(Stream::new).collect();
    let mut written: u64 = 0;
    const BLOCK: u64 = RATE * 10;
    loop {
        let mut block = vec![0_i32; BLOCK as usize];
        let mut alive = false;
        for stream in &mut streams {
            alive |= stream.fill(written, &mut block)?;
        }
        if !alive {
            break;
        }
        // A capture still being read covers the whole block; once all are
        // read, the block ends where the longest capture ends.
        let length = if streams.iter().all(|stream| stream.done) {
            let end = streams.iter().map(Stream::end).max().unwrap_or(written);
            end.saturating_sub(written).min(BLOCK) as usize
        } else {
            BLOCK as usize
        };
        if length == 0 {
            break;
        }
        for value in &block[..length] {
            let sample = (*value).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            out.write_all(&sample.to_le_bytes())
                .map_err(|_| write_failed())?;
        }
        written += length as u64;
    }
    let data_bytes = written * 2;
    out.flush().map_err(|_| write_failed())?;
    let mut file = out.into_inner().map_err(|_| write_failed())?;
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.write_all(&wav_header(data_bytes)))
        .and_then(|()| file.sync_all())
        .map_err(|_| write_failed())
}

/// One capture decoded into absolute meeting positions.
struct Stream {
    reader: RecordingReader,
    pending: std::collections::VecDeque<(u64, Vec<i16>)>,
    done: bool,
}

impl Stream {
    fn new(reader: RecordingReader) -> Self {
        Self {
            reader,
            pending: Default::default(),
            done: false,
        }
    }
    fn end(&self) -> u64 {
        self.pending
            .back()
            .map_or(0, |(start, samples)| start + samples.len() as u64)
    }
    /// Adds this capture's samples in `[from, from + block.len())` to `block`.
    /// False once the capture has nothing at or after `from`.
    fn fill(&mut self, from: u64, block: &mut [i32]) -> Result<bool, String> {
        let until = from + block.len() as u64;
        while !self.done && self.end() < until {
            match self.reader.next_chunk()? {
                Some((first, samples)) => self
                    .pending
                    .push_back((self.reader.offset_samples + first, samples)),
                None => self.done = true,
            }
        }
        while self
            .pending
            .front()
            .is_some_and(|(start, samples)| start + samples.len() as u64 <= from)
        {
            self.pending.pop_front();
        }
        for (start, samples) in &self.pending {
            if *start >= until {
                break;
            }
            for (index, sample) in samples.iter().enumerate() {
                let at = start + index as u64;
                if at >= from && at < until {
                    block[(at - from) as usize] += i32::from(*sample);
                }
            }
        }
        Ok(!self.pending.is_empty() || !self.done)
    }
}

fn wav_header(data_bytes: u64) -> [u8; 44] {
    let data = data_bytes.min(u32::MAX as u64 - 36) as u32;
    let mut header = [0_u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36 + data).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16_u32.to_le_bytes());
    header[20..22].copy_from_slice(&1_u16.to_le_bytes());
    header[22..24].copy_from_slice(&1_u16.to_le_bytes());
    header[24..28].copy_from_slice(&(RATE as u32).to_le_bytes());
    header[28..32].copy_from_slice(&(RATE as u32 * 2).to_le_bytes());
    header[32..34].copy_from_slice(&2_u16.to_le_bytes());
    header[34..36].copy_from_slice(&16_u16.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data.to_le_bytes());
    header
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_recording_reads_back_and_exports_mixed() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("rec-00ff");
        fs::create_dir(&folder).unwrap();
        let mut mic = RecordingWriter::create(&folder.join("microphone.phxrec"), 0).unwrap();
        mic.append(0, &[0.5; 100]).unwrap();
        mic.append(100, &[0.25; 50]).unwrap();
        let mut computer = RecordingWriter::create(&folder.join("computer.phxrec"), 120).unwrap();
        computer.append(0, &[0.25; 60]).unwrap();
        drop((mic, computer));

        let mut reader = RecordingReader::open(&folder.join("microphone.phxrec")).unwrap();
        let (first, samples) = reader.next_chunk().unwrap().unwrap();
        assert_eq!((first, samples.len()), (0, 100));
        assert_eq!(samples[0], (0.5 * i16::MAX as f32).round() as i16);
        assert_eq!(reader.next_chunk().unwrap().unwrap().0, 100);
        assert!(reader.next_chunk().unwrap().is_none());

        // A cut-off last chunk ends the file quietly.
        let path = folder.join("microphone.phxrec");
        let bytes = fs::read(&path).unwrap();
        fs::write(&path, &bytes[..bytes.len() - 7]).unwrap();
        let mut reader = RecordingReader::open(&path).unwrap();
        assert!(reader.next_chunk().unwrap().is_some());
        assert!(reader.next_chunk().unwrap().is_none());
        fs::write(&path, &bytes).unwrap();

        let wav = dir.path().join("out.wav");
        export_wav(&folder, &wav).unwrap();
        let data = fs::read(&wav).unwrap();
        let samples: Vec<i16> = data[44..]
            .chunks_exact(2)
            .map(|p| i16::from_le_bytes([p[0], p[1]]))
            .collect();
        assert_eq!(samples.len(), 180);
        let quarter = (0.25 * i16::MAX as f32).round() as i16;
        assert_eq!(samples[110], quarter);
        // 120..150: both captures overlap and add up.
        assert_eq!(samples[130], quarter * 2);
        assert_eq!(samples[170], quarter);
        assert_eq!(u32::from_le_bytes(data[40..44].try_into().unwrap()), 360);

        assert_eq!(files(&folder).len(), 2);
        assert!(folder_path(dir.path(), "../x").is_none());
    }
}

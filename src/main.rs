use indicatif::{HumanBytes, MultiProgress, ProgressBar, ProgressStyle};
use rayon::prelude::*;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

const TICK: Duration = Duration::from_millis(100);
const CHUNK: usize = 1 << 20;
const MEDIA_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "mp4"];

/// A file that could not be processed, paired with the reason it failed.
type Failure = (String, std::io::Error);

/// Media files found in a directory, paired with any entries that could not be read.
type ScanResult = std::io::Result<(Vec<(PathBuf, u64)>, Vec<Failure>)>;

fn main() {
    let dir = match std::env::args().nth(1) {
        Some(dir) => PathBuf::from(dir),
        None => {
            eprintln!("usage: {} <directory>", env!("CARGO_BIN_NAME"));
            std::process::exit(2);
        }
    };

    let (files, failures) = match scan(&dir) {
        Ok(result) => result,
        Err(e) => fail(&format!("cannot read {}: {}", dir.display(), e)),
    };

    let total_bytes: u64 = files.iter().map(|(_, size)| size).sum();
    let total_files = files.len() as u64;
    let done_files = AtomicU64::new(0);

    let mp = MultiProgress::new();
    let overall = mp.add(ProgressBar::new(total_bytes));
    overall.set_style(
        ProgressStyle::with_template(
            "{elapsed_precise} [{bar:40.cyan/blue}] {binary_bytes}/{binary_total_bytes} {binary_bytes_per_sec} eta {eta} | {msg}",
        )
        .unwrap()
        .progress_chars("=> "),
    );
    overall.set_message(format!("0/{} files", total_files));
    overall.enable_steady_tick(TICK);

    let file_style = ProgressStyle::with_template(
        "  {spinner} {prefix:<8} [{bar:25}] {binary_bytes:>10}/{binary_total_bytes:<10} {binary_bytes_per_sec:>12} {wide_msg}",
    )
    .unwrap()
    .progress_chars("=> ");

    let renamed: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
    // Fold in the entries that could not be read while scanning the directory.
    let failures: Mutex<Vec<Failure>> = Mutex::new(failures);

    let finish_file = |pb: &ProgressBar, size: u64| {
        mp.remove(pb);
        overall.inc(size.saturating_sub(pb.position()));
        let done = done_files.fetch_add(1, Ordering::Relaxed) + 1;
        overall.set_message(format!("{}/{} files", done, total_files));
    };

    files.par_iter().for_each(|(path, size)| {
        let file = path.as_path();
        let ext = file
            .extension()
            .and_then(|x| x.to_str())
            .unwrap_or_default();
        let stem = file
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let display = format!("{}.{}", stem, ext);

        let pb = mp.add(ProgressBar::new(*size));
        pb.set_style(file_style.clone());
        pb.enable_steady_tick(TICK);
        pb.set_prefix("check");
        pb.set_message(display.clone());

        if is_content_hash(stem) {
            finish_file(&pb, *size);
            return;
        }

        // Read and hash in chunks so both bars move while large files are processed.
        pb.set_prefix("hashing");
        let hash = match hash_file(file, &pb, &overall) {
            Ok(hash) => hash,
            Err(e) => {
                report_error(&mp, &failures, display, e);
                finish_file(&pb, *size);
                return;
            }
        };

        let new_file_name = format!("{}.{}", hash, ext);
        let new_full_name = file.with_file_name(&new_file_name);

        if file != new_full_name {
            pb.set_prefix("renaming");
            pb.set_message(format!("{} -> {}", display, new_file_name));
            match std::fs::rename(file, &new_full_name) {
                Ok(()) => renamed.lock().unwrap().push((display, new_file_name)),
                // On Windows rename fails if the target exists; on Unix it silently
                // replaces it, so a duplicate is simply dropped there.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    pb.set_prefix("deleting");
                    pb.set_message(format!("duplicate: {}", display));
                    if let Err(e) = std::fs::remove_file(file) {
                        report_error(&mp, &failures, display, e);
                    }
                }
                Err(e) => report_error(&mp, &failures, display, e),
            }
        }

        finish_file(&pb, *size);
    });

    let mut failures = failures.into_inner().unwrap();
    let failed = failures.len();

    overall.finish_with_message(format!(
        "done: {} files, {}{}",
        total_files,
        HumanBytes(total_bytes),
        if failed == 0 {
            String::new()
        } else {
            format!(", {} failed", failed)
        }
    ));

    let mut renamed = renamed.into_inner().unwrap();
    if !renamed.is_empty() {
        renamed.sort();
        println!("\nRenamed {} file(s):", renamed.len());
        for (old, new) in &renamed {
            println!("  {} -> {}", old, new);
        }
    }

    if failed == 0 {
        return;
    }

    failures.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    eprintln!("\nFailed {} file(s):", failed);
    for (name, err) in &failures {
        eprintln!("  {}: {}", name, err);
    }
    std::process::exit(1);
}

/// Prints `msg` on stderr and exits with a failure status.
fn fail(msg: &str) -> ! {
    eprintln!("{}: {}", env!("CARGO_BIN_NAME"), msg);
    std::process::exit(1);
}

/// True when `ext` matches one of the extensions we treat as media.
fn is_media_extension(ext: &str) -> bool {
    MEDIA_EXTENSIONS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
}

/// Lists the media files directly inside `dir`, sorted by path.
///
/// A single unreadable entry is recorded in `failures` rather than aborting the
/// whole run; only an unreadable directory is propagated to the caller.
fn scan(dir: &Path) -> ScanResult {
    let mut files = Vec::new();
    let mut failures = Vec::new();

    for entry in std::fs::read_dir(dir)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                failures.push(("<entry>".to_owned(), e));
                continue;
            }
        };

        let path = entry.path();
        let is_media = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(is_media_extension);

        if is_media {
            match entry.metadata() {
                Ok(m) => files.push((path, m.len())),
                Err(e) => failures.push((path.display().to_string(), e)),
            }
        }
    }

    files.sort_unstable();
    Ok((files, failures))
}

/// True when `stem` already looks like a hex MD5 digest.
fn is_content_hash(stem: &str) -> bool {
    stem.len() == 32 && stem.chars().all(|c| c.is_ascii_hexdigit())
}

/// Hashes `file` in chunks, advancing both progress bars as bytes are consumed.
fn hash_file(file: &Path, file_pb: &ProgressBar, overall: &ProgressBar) -> std::io::Result<String> {
    let mut reader = std::fs::File::open(file)?;
    let mut ctx = md5::Context::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.consume(&buf[..n]);
        file_pb.inc(n as u64);
        overall.inc(n as u64);
    }
    Ok(format!("{:x}", ctx.compute()))
}

fn report_error(
    mp: &MultiProgress,
    failures: &Mutex<Vec<Failure>>,
    name: String,
    err: std::io::Error,
) {
    // Draw through the progress stream so redraws cannot clobber the message.
    let _ = mp.println(format!("{}: {}", name, err));
    failures.lock().unwrap().push((name, err));
}

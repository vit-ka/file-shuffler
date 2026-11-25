use indicatif::{HumanBytes, MultiProgress, ProgressBar, ProgressStyle};
use rayon::prelude::*;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

const TICK: Duration = Duration::from_millis(100);
const CHUNK: usize = 1 << 20;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let files: Vec<(std::path::PathBuf, u64)> = std::fs::read_dir(&args[1])
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.path().extension().and_then(|x| x.to_str()).map_or(false, |ext| {
                ["jpg", "mp4", "png", "webp", "jpeg", "gif"].contains(&ext)
            })
        })
        .map(|e| (e.path(), e.metadata().map_or(0, |m| m.len())))
        .collect();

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

    let finish_file = |pb: &ProgressBar, size: u64| {
        mp.remove(pb);
        overall.inc(size.saturating_sub(pb.position()));
        let done = done_files.fetch_add(1, Ordering::Relaxed) + 1;
        overall.set_message(format!("{}/{} files", done, total_files));
    };

    files.par_iter().for_each(|(path, size)| {
        let file = path.as_path();
        let ext = file.extension().unwrap().to_str().unwrap();
        let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let display = format!("{}.{}", stem, ext);

        let pb = mp.add(ProgressBar::new(*size));
        pb.set_style(file_style.clone());
        pb.enable_steady_tick(TICK);
        pb.set_prefix("check");
        pb.set_message(display.clone());

        if stem.len() == 32 && stem.chars().all(|c| c.is_ascii_hexdigit()) {
            finish_file(&pb, *size);
            return;
        }

        // Read and hash in chunks so both bars move while large files are processed.
        pb.set_prefix("hashing");
        let mut reader = std::fs::File::open(file).unwrap();
        let mut ctx = md5::Context::new();
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = reader.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            ctx.consume(&buf[..n]);
            pb.inc(n as u64);
            overall.inc(n as u64);
        }
        let hash = format!("{:x}", ctx.compute());
        let new_file_name = format!("{}.{}", hash, ext);
        let new_full_name = file.with_file_name(&new_file_name);

        if file != new_full_name {
            pb.set_prefix("renaming");
            pb.set_message(format!("{} -> {}", display, new_file_name));
            match std::fs::rename(file, &new_full_name) {
                Ok(_) => renamed.lock().unwrap().push((display, new_file_name)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    pb.set_prefix("deleting");
                    pb.set_message(format!("duplicate: {}", display));
                    std::fs::remove_file(file).unwrap();
                }
                Err(e) => panic!("{}", e),
            }
        }

        finish_file(&pb, *size);
    });

    overall.finish_with_message(format!(
        "done: {} files, {}",
        total_files,
        HumanBytes(total_bytes)
    ));

    let renamed = renamed.into_inner().unwrap();
    if !renamed.is_empty() {
        println!("\nRenamed files:");
        for (old, new) in &renamed {
            println!("  {} -> {}", old, new);
        }
    }
}

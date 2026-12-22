//! `horizon-world-pack pack|unpack <world> [--days N] [--seed S]... [--threads N]`
//! makes a stopped world small, or ordinary again.
use horizon_world::{
    nbt::{self, Limits, Tag},
    pack::{Outcome, pack_region, unpack_region},
};
use std::{
    error::Error,
    fs::{File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const HELP: &str = "usage: horizon-world-pack pack <world> [--days N] [--seed S]... [--threads N]
       horizon-world-pack unpack <world> [--threads N]

pack    stores the chunks not saved for N days (7) in the least space. The game
        reads them as before; one it saves again becomes an ordinary chunk.
        --seed: the seed of a world of its own inside this one (Multiverse).
unpack  makes every chunk ordinary again. Do this before an older engine or
        vanilla opens the world: they cannot read packed chunks and would
        generate new land in their place.

Stop the server first. Every packed chunk is unpacked again and compared
before its region file is replaced.";

fn regions(dir: &Path, found: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "region") {
                for file in std::fs::read_dir(&path)? {
                    let file = file?.path();
                    if file.extension().is_some_and(|e| e == "mca") {
                        found.push(file);
                    }
                }
            } else {
                regions(&path, found)?;
            }
        }
    }
    Ok(())
}
/// Every `seed` in the world's own settings.
fn seeds(world: &Path) -> Vec<i64> {
    fn search(tag: &Tag, found: &mut Vec<i64>) {
        if let Tag::Compound(map) = tag {
            for (key, value) in map {
                match value {
                    Tag::Long(seed) if key.to_string_lossy().eq_ignore_ascii_case("seed") => {
                        found.push(*seed);
                    }
                    other => search(other, found),
                }
            }
        }
    }
    let mut found = Vec::new();
    for file in ["data/minecraft/world_gen_settings.dat", "level.dat"] {
        let mut bytes = Vec::new();
        let read = File::open(world.join(file))
            .and_then(|f| flate2::read::GzDecoder::new(f).read_to_end(&mut bytes));
        if read.is_ok()
            && let Ok((root, _)) = nbt::read_named(&bytes, Limits::saved())
        {
            search(&root.tag, &mut found);
        }
    }
    found
}
/// The world's `session.lock`, so no server opens it meanwhile.
fn lock(world: &Path) -> Result<File, Box<dyn Error>> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(world.join("session.lock"))?;
    file.try_lock()
        .map_err(|e| format!("the world is in use, stop its server first ({e})"))?;
    Ok(file)
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(command), Some(world)) = (args.next(), args.next()) else {
        return Err(HELP.into());
    };
    let world = PathBuf::from(world);
    let packing = match command.as_str() {
        "pack" => true,
        "unpack" => false,
        _ => return Err(HELP.into()),
    };
    if !world.join("level.dat").is_file() {
        return Err(format!("{} is not a world folder: no level.dat", world.display()).into());
    }
    let (mut days, mut seeds) = (7u64, seeds(&world));
    let mut threads = std::thread::available_parallelism().map_or(1, |n| n.get().div_ceil(2));
    while let Some(option) = args.next() {
        let value = args.next().ok_or(HELP)?;
        match option.as_str() {
            "--days" => days = value.parse()?,
            "--seed" => seeds.push(value.parse()?),
            "--threads" => threads = value.parse::<usize>()?.max(1),
            _ => return Err(HELP.into()),
        }
    }
    seeds.dedup();
    let _lock = lock(&world)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let older_than = match days {
        0 => u32::MAX,
        days => now
            .saturating_sub(days.saturating_mul(86_400))
            .min(u32::MAX.into()) as u32,
    };

    let mut files = Vec::new();
    regions(&world, &mut files)?;
    files.sort();
    let start = Instant::now();
    let (next, done) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let totals = Mutex::new((Outcome::default(), Vec::new()));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while let Some(path) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let size = std::fs::metadata(path).map_or(0, |m| m.len());
                    let result = match packing {
                        true => pack_region(path, older_than, &seeds),
                        false => unpack_region(path),
                    };
                    let mut totals = totals.lock().unwrap_or_else(|e| e.into_inner());
                    let same = Outcome {
                        before: size,
                        after: size,
                        ..Default::default()
                    };
                    let outcome = result.unwrap_or_else(|e| {
                        totals.1.push(format!("{}: {e}", path.display()));
                        None
                    });
                    let outcome = outcome.unwrap_or(same);
                    totals.0.before += outcome.before;
                    totals.0.after += outcome.after;
                    totals.0.chunks += outcome.chunks;
                    let done = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if done * 10 / files.len() != (done - 1) * 10 / files.len() {
                        println!("{}%", done * 100 / files.len());
                    }
                }
            });
        }
    });
    let (total, errors) = totals.into_inner()?;
    let mb = |bytes: u64| bytes as f64 / 1_048_576.0;
    println!(
        "{} {} chunks in {} region files: {:.1} MB -> {:.1} MB, {:.0} s",
        if packing { "packed" } else { "unpacked" },
        total.chunks,
        files.len(),
        mb(total.before),
        mb(total.after),
        start.elapsed().as_secs_f64()
    );
    if errors.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} region files left as they were:\n{}",
        errors.len(),
        errors.join("\n")
    )
    .into())
}

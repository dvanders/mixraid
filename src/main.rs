use std::collections::BTreeMap;
use std::io::Write;
use std::process::ExitCode;

use mixraid::alloc::{ChunkKind, DriveState, Policy, Pool};
use mixraid::array::Array;
use mixraid::dev::Dev;
use mixraid::filedev::FileDev;
use mixraid::layout::SLAB;
use mixraid::size;

const USAGE: &str = "\
mixraid plan [--parity 1|2] [--max-width N] [--log SIZE] [--fast] DRIVE_SIZE...
    Shows what a pool of drives of these sizes would hold. Writes nothing.
mixraid create [--parity 1|2] [--max-width N] [--log SIZE] [--fast|--slow] FILE...
    Makes a new pool on these files. What they held is gone. Files
    after --fast are drives without seek times, such as flash; after
    --slow, drives with. Before either, a block device is what the
    kernel says it is and a regular file is slow. If at least three
    drives are fast, the log is kept on fast drives only.
mixraid serve FILE...
    Serves the pool on these files as /dev/ublkbN until it is stopped.
mixraid stop N
    Stops /dev/ublkbN.
mixraid scrub FILE...
    Verifies every written stripe, repairing what it can.
mixraid replace N NEW FILE...
    Rebuilds drive N, which is missing, onto NEW, a file at least as
    big, from the pool's other drives FILE. What NEW held is gone. If
    interrupted, serve or scrub carries on with NEW among FILE.
mixraid add [--fast|--slow] NEW FILE...
    Takes NEW, a file of any size from one slab up, into the pool, moves
    slabs onto it until free space is even, repacks narrow chunks into
    wider ones, and grows the device by the chunks that then fit. What
    NEW held is gone. The filesystem on the device is grown separately.
mixraid rebalance FILE...
    Carries on with an add that was interrupted. Name every file, the
    added one too.
mixraid remove N FILE...
    Takes drive N out of the pool, moving what it holds to the others.
    N may be a drive that is missing; else name its file with the rest.
    If the others have too little room, says how small the device must
    be made first. If interrupted, the same command carries on.
mixraid cancel FILE...
    Has the scrub, replace, add, rebalance or remove that is running on
    a served pool give up at its next pause.
mixraid shrink SIZE FILE...
    Cuts the device of a pool that is not being served down to SIZE,
    rounded up to a whole slab's worth. What is stored past the new end
    is gone: shrink the filesystem first, to SIZE or less.
mixraid status FILE...
    Shows a pool's drives and size, as its map on FILE has them. Changes
    nothing, and works while the pool is served.

Scrub, replace, add, rebalance and remove work on a pool whether or not
it is being served: if it is, the serving process does the work between
the device's requests, and FILE need only name enough of the pool's
files to find it.

Sizes: 12.7T or 12.7TiB (binary, as lsblk prints), 14TB (decimal, as on
the label), or bytes. Defaults: --parity 2, --max-width 16, --log 4G.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mixraid: {e}");
            ExitCode::from(2)
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("plan") => plan(&args[1..]),
        Some("create") => create(&args[1..]),
        Some("serve") => serve(&args[1..]),
        Some("stop") => stop(&args[1..]),
        Some("scrub") => scrub(&args[1..]),
        Some("replace") => replace(&args[1..]),
        Some("add") => add(&args[1..]),
        Some("rebalance") => rebalance(&args[1..]),
        Some("cancel") => cancel(&args[1..]),
        Some("shrink") => shrink(&args[1..]),
        Some("remove") => remove(&args[1..]),
        Some("status") => status(&args[1..]),
        Some("-h" | "--help" | "help") | None => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => Err(format!("unknown command {other}\n{USAGE}")),
    }
}

/// The options `plan` and `create` share, and what is left.
/// Whether a drive is fast: as an option said, else as the kernel says
/// of a block device, else not.
fn class(said: Option<bool>, path: &str) -> bool {
    said.or(mixraid::filedev::is_fast(std::path::Path::new(path))).unwrap_or(false)
}

/// The layout options, and the files or sizes with what `--fast` or
/// `--slow` before them said, if either did.
type Layout = (Policy, u32, Vec<(String, Option<bool>)>);

fn layout_args(args: &[String]) -> Result<Layout, String> {
    let mut policy = Policy::default();
    let mut log = 4 * SLAB;
    let mut rest = Vec::new();
    let mut fast = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--parity" => {
                policy.parity = value("--parity")?.parse().map_err(|_| "--parity: 1 or 2")?
            }
            "--max-width" => {
                policy.max_width =
                    value("--max-width")?.parse().map_err(|_| "--max-width: a number")?
            }
            "--log" => log = size::parse(value("--log")?)?,
            "--fast" => fast = Some(true),
            "--slow" => fast = Some(false),
            s if s.starts_with('-') => return Err(format!("unknown option {s}\n{USAGE}")),
            s => rest.push((s.to_string(), fast)),
        }
    }
    Ok((policy, log.div_ceil(SLAB) as u32, rest))
}

fn open_all(paths: &[String]) -> Result<Vec<FileDev>, String> {
    if paths.is_empty() {
        return Err(format!("no files given\n{USAGE}"));
    }
    paths
        .iter()
        .map(|p| FileDev::open(std::path::Path::new(p)).map_err(|e| format!("{p}: {e}")))
        .collect()
}

fn assemble(paths: &[String]) -> Result<Array<FileDev>, String> {
    Array::assemble(open_all(paths)?).map_err(|e| format!("cannot open the pool: {e:?}"))
}

type Out<'a> = &'a mut dyn Write;

/// Output that nobody may be reading any more is not an error.
macro_rules! say {
    ($out:expr, $($arg:tt)*) => {{ let _ = writeln!($out, $($arg)*); }};
}

fn describe(a: &Array<FileDev>, out: Out) {
    let pool = a.pool();
    say!(out, "pool {:016x}, map generation {}, parity {}", pool.id, pool.generation, pool.policy.parity);
    for d in &pool.drives {
        let fast = if d.fast { "  fast" } else { "" };
        say!(out, "  drive {} {:>12}  {:?}{fast}", d.id, size::show(d.bytes), d.state);
    }
    say!(out, "size {}", size::show(a.size()));
}

/// The pool these files are of, if a process is serving it: its
/// commands then go to that process.
fn served(paths: &[String]) -> Option<u64> {
    let devs: Vec<FileDev> =
        paths.iter().filter_map(|p| FileDev::open_read_only(std::path::Path::new(p)).ok()).collect();
    let (pool, _) = Array::look(devs).ok()?;
    // Asked for nothing: is anyone there?
    let listening = mixraid::ctl::ask(pool.id, &["hello".to_string()], &mut std::io::sink());
    listening.map(|_| pool.id)
}

fn absolute(path: &str) -> Result<String, String> {
    let p = std::fs::canonicalize(path).map_err(|e| format!("{path}: {e}"))?;
    Ok(p.to_string_lossy().into_owned())
}

/// Runs a command in the process that serves the pool.
fn remote(pool: u64, args: &[String]) -> Result<(), String> {
    mixraid::ctl::ask(pool, args, &mut std::io::stdout())
        .unwrap_or(Err("the process serving the pool has gone".into()))
}

/// A command as the serving process runs it for another.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn admin(a: &mut Array<FileDev>, args: &[String], out: Out) -> Result<(), String> {
    let number = |s: &String| s.parse::<u16>().map_err(|_| format!("{s} is not a drive number"));
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["hello"] => Ok(()),
        ["scrub"] => do_scrub(a, out),
        ["replace", _, new] => do_replace(a, number(&args[1])?, new, out),
        ["add", new, fast] => do_add(a, new, fast == "fast", out),
        ["rebalance"] => do_rebalance(a, out),
        ["remove", _] => do_remove(a, number(&args[1])?, out),
        _ => Err(format!("{} cannot be done while the pool is served", args.join(" "))),
    }
}

fn create(args: &[String]) -> Result<(), String> {
    let (policy, log_slabs, files) = layout_args(args)?;
    let paths: Vec<String> = files.iter().map(|f| f.0.clone()).collect();
    let devs = open_all(&paths)?;
    let sizes: Vec<u64> = devs.iter().map(|d| d.size()).collect();
    let mut id = [0u8; 8];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut id))
        .map_err(|e| format!("/dev/urandom: {e}"))?;
    let mut pool = Pool::new(policy, &sizes)?.with_id(u64::from_le_bytes(id));
    for (d, (path, said)) in pool.drives.iter_mut().zip(&files) {
        d.fast = class(*said, path);
    }
    pool.alloc_log(log_slabs)?;
    pool.fill();
    if pool.data_bytes() == 0 {
        return Err("these files are too small or too few for a pool".into());
    }
    let a = Array::create(pool, devs).map_err(|e| format!("cannot create the pool: {e:?}"))?;
    describe(&a, &mut std::io::stdout());
    Ok(())
}

fn status(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err(format!("no files given\n{USAGE}"));
    }
    let devs = args
        .iter()
        .map(|p| FileDev::open_read_only(std::path::Path::new(p)).map_err(|e| format!("{p}: {e}")))
        .collect::<Result<Vec<_>, String>>()?;
    let (pool, here) = Array::look(devs).map_err(|e| format!("cannot read the pool: {e:?}"))?;
    println!("pool {:016x}, map generation {}, parity {}", pool.id, pool.generation, pool.policy.parity);
    for (d, here) in pool.drives.iter().zip(here) {
        let absent = if here || d.state.gone() { "" } else { "  (not among the files)" };
        let fast = if d.fast { "  fast" } else { "" };
        println!("  drive {} {:>12}  {:?}{fast}{absent}", d.id, size::show(d.bytes), d.state);
    }
    let mut log: Vec<u16> = pool
        .chunks
        .iter()
        .filter(|c| c.kind == ChunkKind::Log)
        .flat_map(|c| c.members.iter().map(|m| m.drive))
        .collect();
    log.sort_unstable();
    log.dedup();
    println!("log on drives {log:?}");
    println!("size {}", size::show(mixraid::geom::AddrMap::new(&pool).size()));
    Ok(())
}

fn scrub(args: &[String]) -> Result<(), String> {
    if let Some(pool) = served(args) {
        return remote(pool, &["scrub".into()]);
    }
    do_scrub(&mut assemble(args)?, &mut std::io::stdout())
}

fn do_scrub(a: &mut Array<FileDev>, out: Out) -> Result<(), String> {
    let rebuilt = a.resume_rebuilds().map_err(|e| format!("rebuild: {e:?}"))?;
    if rebuilt > 0 {
        say!(out, "rebuilt {rebuilt} stripes first");
    }
    let evicted = a.evicted;
    let r = a.scrub();
    say!(out, "{} stripes checked{}", r.stripes, if r.stopped { ", then stopped" } else { "" });
    if a.evicted > evicted {
        say!(out, "gave up {} drive(s) that refused a write; see status", a.evicted - evicted);
    }
    say!(
        out,
        "repaired: {} data blocks, {} parity blocks, {} checksums; {} stripes with parity that did not match",
        r.repaired.data_repaired, r.repaired.parity_repaired, r.repaired.csum_repaired, r.repaired.parity_rewritten
    );
    if !r.lost.is_empty() {
        return Err(format!("{} stripes could not be restored: {:?}", r.lost.len(), &r.lost[..r.lost.len().min(8)]));
    }
    Ok(())
}

fn replace(args: &[String]) -> Result<(), String> {
    let [n, new, rest @ ..] = args else {
        return Err(format!("replace needs a drive number, the new file and the pool's files\n{USAGE}"));
    };
    let n: u16 = n.parse().map_err(|_| "replace: the drive number comes first")?;
    if let Some(pool) = served(rest) {
        return remote(pool, &["replace".into(), n.to_string(), absolute(new)?]);
    }
    do_replace(&mut assemble(rest)?, n, new, &mut std::io::stdout())
}

fn do_replace(a: &mut Array<FileDev>, n: u16, new: &str, out: Out) -> Result<(), String> {
    let drive = a.pool().drives.get(n as usize).ok_or(format!("the pool has no drive {n}"))?;
    if drive.state == DriveState::Ok {
        return Err(format!("drive {n} is there and well; it has to be missing to be replaced"));
    }
    if drive.state == DriveState::Removed {
        return Err(format!("drive {n} was taken out of the pool; add a drive instead"));
    }
    let dev = FileDev::open(std::path::Path::new(new)).map_err(|e| format!("{new}: {e}"))?;
    if dev.size() < drive.bytes {
        return Err(format!("{new} is smaller than drive {n} ({})", size::show(drive.bytes)));
    }
    let rebuilt = a.replace(n, dev).map_err(|e| format!("rebuild: {e:?}"))?;
    say!(out, "rebuilt {rebuilt} stripes onto {new}");
    describe(a, out);
    Ok(())
}

fn shrink(args: &[String]) -> Result<(), String> {
    let [to, rest @ ..] = args else {
        return Err(format!("shrink needs the new size and the pool's files\n{USAGE}"));
    };
    let to = size::parse(to)?;
    if served(rest).is_some() {
        return Err("the pool is being served; stop the device before it is made smaller".into());
    }
    let mut a = assemble(rest)?;
    let before = a.size();
    a.shrink(to).map_err(|e| format!("shrink: {e:?}"))?;
    describe(&a, &mut std::io::stdout());
    println!("smaller by {} ({} bytes now)", size::show(before - a.size()), a.size());
    Ok(())
}

fn remove(args: &[String]) -> Result<(), String> {
    let [n, rest @ ..] = args else {
        return Err(format!("remove needs a drive number and the pool's files\n{USAGE}"));
    };
    let n: u16 = n.parse().map_err(|_| "remove: the drive number comes first")?;
    if let Some(pool) = served(rest) {
        return remote(pool, &["remove".into(), n.to_string()]);
    }
    do_remove(&mut assemble(rest)?, n, &mut std::io::stdout())
}

/// Says how far a job is, now and then.
fn progress(out: Out, n: u64, what: &str) {
    if n.is_power_of_two() || n.is_multiple_of(32) {
        say!(out, "{n} {what}");
    }
}

fn do_remove(a: &mut Array<FileDev>, n: u16, out: Out) -> Result<(), String> {
    use mixraid::array::Error;
    let before = a.size();
    match a.remove(n, |steps| progress(out, steps, "steps")) {
        Ok(_) => say!(out, "drive {n} is out of the pool; its file is no longer part of it"),
        Err(Error::NoRoom) => {
            let fits = a.size_without(n).unwrap_or(0);
            return Err(format!(
                "the other drives have too little room for what drive {n} holds.\n\
                 Without it the device can be {fits} bytes ({}) at most; it is {before} bytes.\n\
                 Shrink the filesystem to that or less, stop the device, then: mixraid shrink {fits} FILE...",
                size::show(fits)
            ));
        }
        Err(Error::CannotRemove) => {
            return Err(format!("drive {n} cannot be taken out: no such drive, or too few would be left"));
        }
        Err(e) => return Err(format!("remove: {e:?}")),
    }
    describe(a, out);
    if a.size() > before {
        say!(out, "grown by {}; grow the filesystem to use it", size::show(a.size() - before));
    }
    Ok(())
}

fn add(args: &[String]) -> Result<(), String> {
    let (said, args) = match args.first().map(String::as_str) {
        Some("--fast") => (Some(true), &args[1..]),
        Some("--slow") => (Some(false), &args[1..]),
        _ => (None, args),
    };
    let [new, rest @ ..] = args else {
        return Err(format!("add needs the new file and the pool's files\n{USAGE}"));
    };
    let fast = class(said, new);
    if let Some(pool) = served(rest) {
        let fast = if fast { "fast" } else { "slow" };
        return remote(pool, &["add".into(), absolute(new)?, fast.into()]);
    }
    // If an earlier add was cut short, NEW may be the pool's already,
    // and opening the pool without it would give it up.
    let mut all = rest.to_vec();
    all.push(new.clone());
    let mut a = match Array::assemble(open_all(&all)?) {
        Ok(a) => a,
        Err(mixraid::array::Error::MixedPools) => assemble(rest)?,
        Err(e) => return Err(format!("cannot open the pool: {e:?}")),
    };
    do_add(&mut a, new, fast, &mut std::io::stdout())
}

fn do_add(a: &mut Array<FileDev>, new: &str, fast: bool, out: Out) -> Result<(), String> {
    let path = std::path::Path::new(new);
    // The pool holds NEW open and locked if it is a member.
    let probe = FileDev::open_read_only(path).map_err(|e| format!("{new}: {e}"))?;
    match a.member(&probe) {
        Some(n) => say!(out, "{new} is drive {n} of the pool already"),
        None => {
            let dev = FileDev::open(path).map_err(|e| format!("{new}: {e}"))?;
            let n = a.add_as(dev, fast).map_err(|e| format!("{new}: {e:?}"))?;
            say!(out, "{new} is drive {n}{}", if fast { ", a fast one" } else { "" });
        }
    }
    do_rebalance(a, out)
}

fn rebalance(args: &[String]) -> Result<(), String> {
    if let Some(pool) = served(args) {
        return remote(pool, &["rebalance".into()]);
    }
    do_rebalance(&mut assemble(args)?, &mut std::io::stdout())
}

fn do_rebalance(a: &mut Array<FileDev>, out: Out) -> Result<(), String> {
    let before = a.size();
    let (moves, widened, chunks) =
        a.rebalance(|n| progress(out, n, "slabs moved")).map_err(|e| format!("rebalance: {e:?}"))?;
    say!(out, "{moves} slabs moved, {widened} wider chunks filled from narrow ones, {chunks} chunks made");
    describe(a, out);
    if a.size() > before {
        say!(out, "grown by {}; grow the filesystem to use it", size::show(a.size() - before));
    }
    Ok(())
}

fn cancel(args: &[String]) -> Result<(), String> {
    match served(args) {
        Some(pool) => remote(pool, &["cancel".into()]),
        None => Err("nothing is serving this pool".into()),
    }
}

#[cfg(target_os = "linux")]
fn serve(args: &[String]) -> Result<(), String> {
    let mut a = assemble(args)?;
    describe(&a, &mut std::io::stdout());
    let rebuilt = a.resume_rebuilds().map_err(|e| format!("rebuild: {e:?}"))?;
    if rebuilt > 0 {
        println!("rebuilt {rebuilt} stripes");
    }
    mixraid::serve::serve(a, Box::new(admin))
}

#[cfg(target_os = "linux")]
fn stop(args: &[String]) -> Result<(), String> {
    let id = args.first().and_then(|s| s.parse().ok()).ok_or("stop needs a device number")?;
    mixraid::serve::stop(id)
}

#[cfg(not(target_os = "linux"))]
fn serve(_: &[String]) -> Result<(), String> {
    Err("serving a block device needs Linux and its ublk driver".into())
}

#[cfg(not(target_os = "linux"))]
fn stop(_: &[String]) -> Result<(), String> {
    Err("serving a block device needs Linux and its ublk driver".into())
}

fn plan(args: &[String]) -> Result<(), String> {
    let (policy, log_slabs, sizes) = layout_args(args)?;
    let drives = sizes.iter().map(|s| size::parse(&s.0)).collect::<Result<Vec<u64>, String>>()?;
    if drives.is_empty() {
        return Err(format!("no drive sizes given\n{USAGE}"));
    }

    let mut pool = Pool::new(policy, &drives)?;
    for (d, (_, said)) in pool.drives.iter_mut().zip(&sizes) {
        d.fast = *said == Some(true);
    }
    pool.alloc_log(log_slabs)?;
    pool.fill();

    // width -> (chunks, data bytes)
    let mut bands: BTreeMap<usize, (u64, u64)> = BTreeMap::new();
    for c in pool.chunks.iter().filter(|c| matches!(c.kind, ChunkKind::Parity { .. })) {
        let b = bands.entry(c.width()).or_default();
        b.0 += 1;
        b.1 += c.data_bytes();
    }

    println!("{} drives, {} raw, parity {}", drives.len(), size::show(pool.raw_bytes()), policy.parity);
    println!();
    println!("{:>6} {:>8} {:>12} {:>12}", "width", "chunks", "raw", "data");
    for (w, (n, data)) in bands.iter().rev() {
        println!("{:>6} {:>8} {:>12} {:>12}", w, n, size::show(n * *w as u64 * SLAB), size::show(*data));
    }
    println!();
    let data = pool.data_bytes();
    let raw = pool.raw_bytes();
    println!("usable   {:>12}  ({:.1}% of raw)", size::show(data), 100.0 * data as f64 / raw.max(1) as f64);
    println!("log      {:>12}  x3 copies", size::show(log_slabs as u64 * SLAB));
    let stranded = pool.stranded_slabs();
    if stranded > 0 {
        println!(
            "unused   {:>12}  free on fewer than {} drives, so no chunk fits:",
            size::show(stranded * SLAB),
            policy.min_width()
        );
        for d in pool.drives.iter().filter(|d| d.free_slabs() > 0) {
            println!("           drive {} ({}): {}", d.id, size::show(d.bytes), size::show(d.free_slabs() as u64 * SLAB));
        }
    }
    if data == 0 {
        return Err(format!("a parity-{} pool needs at least {} drives", policy.parity, policy.min_width()));
    }
    Ok(())
}

use std::collections::BTreeMap;
use std::process::ExitCode;

use mixraid::alloc::{ChunkKind, DriveState, Policy, Pool};
use mixraid::array::Array;
use mixraid::dev::Dev;
use mixraid::filedev::FileDev;
use mixraid::layout::SLAB;
use mixraid::size;

const USAGE: &str = "\
mixraid plan [--parity 1|2] [--max-width N] [--log SIZE] DRIVE_SIZE...
    Shows what a pool of drives of these sizes would hold. Writes nothing.
mixraid create [--parity 1|2] [--max-width N] [--log SIZE] FILE...
    Makes a new pool on these files. What they held is gone.
mixraid serve FILE...
    Serves the pool on these files as /dev/ublkbN until it is stopped.
mixraid stop N
    Stops /dev/ublkbN.
mixraid scrub FILE...
    Verifies every written stripe of a pool that is not being served.
mixraid replace N NEW FILE...
    Rebuilds drive N of a pool that is not being served onto NEW, a file
    at least as big, from the pool's other drives FILE. What NEW held is
    gone. If interrupted, serve or scrub carries on with NEW among FILE.
mixraid add NEW FILE...
    Takes NEW, a file of any size from one slab up, into a pool that is
    not being served, moves slabs onto it until free space is even, and
    grows the pool by the chunks that then fit. What NEW held is gone.
    The filesystem on the device is grown separately, once it is served.
mixraid rebalance FILE...
    Carries on with an add that was interrupted. Name every file, the
    added one too.
mixraid shrink SIZE FILE...
    Cuts the device of a pool that is not being served down to SIZE,
    rounded up to a whole slab's worth. What is stored past the new end
    is gone: shrink the filesystem first, to SIZE or less.
mixraid remove N FILE...
    Takes drive N out of a pool that is not being served, moving what it
    holds to the others. N may be a drive that is missing; else name its
    file with the rest. If the others have too little room, says how
    small the device must be made first. If interrupted, the same
    command carries on.
mixraid status FILE...
    Shows a pool's drives and size, as its map on FILE has them. Changes
    nothing, and works while the pool is served.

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
        Some("rebalance") => rebalance(&mut assemble(&args[1..])?),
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
fn layout_args(args: &[String]) -> Result<(Policy, u32, Vec<String>), String> {
    let mut policy = Policy::default();
    let mut log = 4 * SLAB;
    let mut rest = Vec::new();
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
            s if s.starts_with('-') => return Err(format!("unknown option {s}\n{USAGE}")),
            s => rest.push(s.to_string()),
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

fn describe(a: &Array<FileDev>) {
    let pool = a.pool();
    println!("pool {:016x}, map generation {}, parity {}", pool.id, pool.generation, pool.policy.parity);
    for d in &pool.drives {
        println!("  drive {} {:>12}  {:?}", d.id, size::show(d.bytes), d.state);
    }
    println!("size {}", size::show(a.size()));
}

fn create(args: &[String]) -> Result<(), String> {
    let (policy, log_slabs, paths) = layout_args(args)?;
    let devs = open_all(&paths)?;
    let sizes: Vec<u64> = devs.iter().map(|d| d.size()).collect();
    let mut id = [0u8; 8];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut id))
        .map_err(|e| format!("/dev/urandom: {e}"))?;
    let mut pool = Pool::new(policy, &sizes)?.with_id(u64::from_le_bytes(id));
    pool.alloc_log(log_slabs)?;
    pool.fill();
    if pool.data_bytes() == 0 {
        return Err("these files are too small or too few for a pool".into());
    }
    let a = Array::create(pool, devs).map_err(|e| format!("cannot create the pool: {e:?}"))?;
    describe(&a);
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
        println!("  drive {} {:>12}  {:?}{absent}", d.id, size::show(d.bytes), d.state);
    }
    println!("size {}", size::show(mixraid::geom::AddrMap::new(&pool).size()));
    Ok(())
}

fn scrub(args: &[String]) -> Result<(), String> {
    let mut a = assemble(args)?;
    let rebuilt = a.resume_rebuilds().map_err(|e| format!("rebuild: {e:?}"))?;
    if rebuilt > 0 {
        println!("rebuilt {rebuilt} stripes first");
    }
    let r = a.scrub();
    println!("{} stripes checked", r.stripes);
    if a.evicted > 0 {
        println!("gave up {} drive(s) that refused a write; see status", a.evicted);
    }
    println!(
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
    let mut a = assemble(rest)?;
    let drive = a.pool().drives.get(n as usize).ok_or(format!("the pool has no drive {n}"))?;
    if drive.state == DriveState::Ok {
        return Err(format!("drive {n} is there and well; leave its file out to replace it"));
    }
    let dev = FileDev::open(std::path::Path::new(new)).map_err(|e| format!("{new}: {e}"))?;
    if dev.size() < drive.bytes {
        return Err(format!("{new} is smaller than drive {n} ({})", size::show(drive.bytes)));
    }
    let rebuilt = a.replace(n, dev).map_err(|e| format!("rebuild: {e:?}"))?;
    println!("rebuilt {rebuilt} stripes onto {new}");
    describe(&a);
    Ok(())
}

fn shrink(args: &[String]) -> Result<(), String> {
    let [to, rest @ ..] = args else {
        return Err(format!("shrink needs the new size and the pool's files\n{USAGE}"));
    };
    let to = size::parse(to)?;
    let mut a = assemble(rest)?;
    let before = a.size();
    a.shrink(to).map_err(|e| format!("shrink: {e:?}"))?;
    describe(&a);
    println!("smaller by {} ({} bytes now)", size::show(before - a.size()), a.size());
    Ok(())
}

fn remove(args: &[String]) -> Result<(), String> {
    use mixraid::array::Error;
    use std::io::Write;
    let [n, rest @ ..] = args else {
        return Err(format!("remove needs a drive number and the pool's files\n{USAGE}"));
    };
    let n: u16 = n.parse().map_err(|_| "remove: the drive number comes first")?;
    let mut a = assemble(rest)?;
    let before = a.size();
    let steps = a.remove(n, |n| {
        eprint!("\r{n} steps");
        let _ = std::io::stderr().flush();
    });
    match steps {
        Ok(steps) => {
            if steps > 0 {
                eprintln!();
            }
            println!("drive {n} is out of the pool; its file is no longer part of it");
        }
        Err(Error::NoRoom) => {
            let fits = a.size_without(n).unwrap_or(0);
            return Err(format!(
                "the other drives have too little room for what drive {n} holds.\n\
                 Without it the device can be {fits} bytes ({}) at most; it is {before} bytes.\n\
                 Shrink the filesystem to that or less, then: mixraid shrink {fits} FILE...",
                size::show(fits)
            ));
        }
        Err(Error::CannotRemove) => {
            return Err(format!("drive {n} cannot be taken out: no such drive, or too few would be left"));
        }
        Err(e) => return Err(format!("remove: {e:?}")),
    }
    describe(&a);
    if a.size() > before {
        println!("grown by {}; grow the filesystem once the pool is served", size::show(a.size() - before));
    }
    Ok(())
}

fn add(args: &[String]) -> Result<(), String> {
    let [new, rest @ ..] = args else {
        return Err(format!("add needs the new file and the pool's files\n{USAGE}"));
    };
    let path = std::path::Path::new(new);
    // If an earlier add was cut short, NEW may be the pool's already,
    // and opening the pool without it would give it up.
    let mut all = rest.to_vec();
    all.push(new.clone());
    let mut a = match Array::assemble(open_all(&all)?) {
        Ok(a) => a,
        Err(mixraid::array::Error::MixedPools) => assemble(rest)?,
        Err(e) => return Err(format!("cannot open the pool: {e:?}")),
    };
    // The pool holds NEW open and locked if it is a member.
    let probe = FileDev::open_read_only(path).map_err(|e| format!("{new}: {e}"))?;
    match a.member(&probe) {
        Some(n) => println!("{new} is drive {n} of the pool already"),
        None => {
            let dev = FileDev::open(path).map_err(|e| format!("{new}: {e}"))?;
            let n = a.add(dev).map_err(|e| format!("{new}: {e:?}"))?;
            println!("{new} is drive {n}");
        }
    }
    rebalance(&mut a)
}

fn rebalance(a: &mut Array<FileDev>) -> Result<(), String> {
    use std::io::Write;
    let before = a.size();
    let (moves, widened, chunks) = a
        .rebalance(|n| {
            eprint!("\rmoved {n} slabs");
            let _ = std::io::stderr().flush();
        })
        .map_err(|e| format!("rebalance: {e:?}"))?;
    if moves > 0 {
        eprintln!();
    }
    println!("{moves} slabs moved, {widened} wider chunks filled from narrow ones, {chunks} chunks made");
    describe(a);
    if a.size() > before {
        println!("grown by {}; grow the filesystem once the pool is served", size::show(a.size() - before));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn serve(args: &[String]) -> Result<(), String> {
    let mut a = assemble(args)?;
    describe(&a);
    let rebuilt = a.resume_rebuilds().map_err(|e| format!("rebuild: {e:?}"))?;
    if rebuilt > 0 {
        println!("rebuilt {rebuilt} stripes");
    }
    mixraid::serve::serve(a)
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
    let drives = sizes.iter().map(|s| size::parse(s)).collect::<Result<Vec<u64>, String>>()?;
    if drives.is_empty() {
        return Err(format!("no drive sizes given\n{USAGE}"));
    }

    let mut pool = Pool::new(policy, &drives)?;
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

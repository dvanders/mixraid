use std::collections::BTreeMap;
use std::process::ExitCode;

use mixraid::alloc::{ChunkKind, Policy, Pool};
use mixraid::layout::SLAB;
use mixraid::size;

const USAGE: &str = "\
mixraid plan [--parity 1|2] [--max-width N] [--log SIZE] DRIVE_SIZE...
    Shows what a pool of drives of these sizes would hold. Writes nothing.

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
        Some("-h" | "--help" | "help") | None => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => Err(format!("unknown command {other}\n{USAGE}")),
    }
}

/// The options, and what is left.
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
    for c in pool.chunks.iter().filter(|c| c.kind != ChunkKind::Log) {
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

//! One thread owns the array while it is served. Requests from the
//! block device and commands from other `mixraid` processes reach it
//! through a channel, and a long job (scrub, rebuild, slab moves) lets
//! the requests that have piled up in between its batches of stripes.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};

use crate::alloc::DriveState;
use crate::array::{Array, Error};
use crate::dev::Dev;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Read,
    Write,
    Flush,
    Discard,
}

/// A request on its way to the owner. The buffer is the sender's, who
/// waits for `done` before touching it again.
struct Io {
    op: Op,
    off: u64,
    buf: *mut u8,
    len: usize,
    done: SyncSender<Result<(), Error>>,
}

// SAFETY: `buf` is only used by the owner between the request being
// sent and `done` being answered, while the sender does nothing but
// wait for that answer.
unsafe impl Send for Io {}

enum Req {
    Io(Io),
    /// A command and where its output goes.
    Admin(Vec<String>, Box<dyn Write + Send>),
    /// The job that is running should give up.
    Cancel,
    Quit,
}

/// Runs a command on the array, writing what it has to say.
pub type Admin<D> = Box<dyn FnMut(&mut Array<D>, &[String], &mut dyn Write) -> Result<(), String> + Send>;

/// The way to the owner: reads and writes like the array's own, from
/// any thread, each waiting for its answer.
pub struct Handle {
    tx: Sender<Req>,
    done: SyncSender<Result<(), Error>>,
    answer: Receiver<Result<(), Error>>,
}

/// Makes handles, and unlike them can be shared between threads.
#[derive(Clone)]
pub struct Door(Sender<Req>);

impl Door {
    pub fn handle(&self) -> Handle {
        Handle::new(self.0.clone())
    }
}

impl Clone for Handle {
    fn clone(&self) -> Handle {
        Handle::new(self.tx.clone())
    }
}

impl Handle {
    fn new(tx: Sender<Req>) -> Handle {
        let (done, answer) = sync_channel(1);
        Handle { tx, done, answer }
    }

    pub fn door(&self) -> Door {
        Door(self.tx.clone())
    }

    fn io(&self, op: Op, off: u64, buf: *mut u8, len: usize) -> Result<(), Error> {
        let io = Io { op, off, buf, len, done: self.done.clone() };
        if self.tx.send(Req::Io(io)).is_err() {
            return Err(Error::Stopped);
        }
        // The owner answers every request it takes; if it is gone the
        // buffer is no longer in anyone's hands.
        self.answer.recv().unwrap_or(Err(Error::Stopped))
    }

    pub fn read(&self, off: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.io(Op::Read, off, buf.as_mut_ptr(), buf.len())
    }

    pub fn write(&self, off: u64, data: &[u8]) -> Result<(), Error> {
        self.io(Op::Write, off, data.as_ptr() as *mut u8, data.len())
    }

    pub fn flush(&self) -> Result<(), Error> {
        self.io(Op::Flush, 0, std::ptr::null_mut(), 0)
    }

    pub fn discard(&self, off: u64, len: u64) -> Result<(), Error> {
        self.io(Op::Discard, off, std::ptr::null_mut(), len as usize)
    }

    /// Runs a command as another process would ask for it.
    pub fn admin(&self, args: &[&str], out: Box<dyn Write + Send>) {
        let _ = self.tx.send(Req::Admin(args.iter().map(|s| s.to_string()).collect(), out));
    }

    /// Asks the job that is running to give up.
    pub fn cancel(&self) {
        let _ = self.tx.send(Req::Cancel);
    }

    /// Has the owner stop: a job that is running gives up first.
    pub fn quit(&self) {
        let _ = self.tx.send(Req::Quit);
    }
}

fn do_io<D: Dev>(a: &mut Array<D>, io: Io) {
    let evicted = a.evicted;
    let done = match io.op {
        // SAFETY: see `Io`; the sender made `buf` from a slice of
        // `len` bytes, writable for a read.
        Op::Read => a.read(io.off, unsafe { std::slice::from_raw_parts_mut(io.buf, io.len) }),
        Op::Write => a.write(io.off, unsafe { std::slice::from_raw_parts(io.buf, io.len) }),
        Op::Flush => a.flush(),
        Op::Discard => a.discard(io.off, io.len as u64).map(|_| ()),
    };
    if a.evicted > evicted {
        let gone: Vec<_> =
            a.pool().drives.iter().filter(|d| d.state == DriveState::Missing).map(|d| d.id).collect();
        eprintln!("mixraid: gave up a drive that refused a write; drives gone now: {gone:?}");
    }
    let _ = io.done.send(done);
}

/// The last line of a command's output says how it went.
const STATUS: char = '\u{1}';

fn finish(out: &mut dyn Write, done: &Result<(), String>) {
    let _ = match done {
        Ok(()) => writeln!(out, "{STATUS}OK"),
        Err(e) => writeln!(out, "{STATUS}ERR {}", e.replace('\n', "\u{2}")),
    };
    let _ = out.flush();
}

/// A channel to an owner that is yet to run.
pub fn channel_to_owner() -> (Handle, Inbox) {
    let (tx, rx) = channel();
    (Handle::new(tx), Inbox(Arc::new(Mutex::new(rx))))
}

pub struct Inbox(Arc<Mutex<Receiver<Req>>>);

/// Owns the array until told to quit: answers requests, runs commands
/// through `admin`, and tells `resized` when a command has changed
/// the size of the device. Returns the array, flushed.
pub fn own<D: Dev + 'static>(
    mut array: Array<D>,
    inbox: Inbox,
    mut admin: Admin<D>,
    mut resized: impl FnMut(u64),
) -> (Array<D>, Result<(), Error>) {
    let rx = inbox.0;
    let quit = Arc::new(AtomicBool::new(false));
    // What a job lets in between its batches.
    let (waiting, quitting) = (rx.clone(), quit.clone());
    array.set_breather(Some(Box::new(move |a| loop {
        let req = waiting.lock().unwrap().try_recv();
        match req {
            Ok(Req::Io(io)) => do_io(a, io),
            Ok(Req::Admin(_, mut out)) => finish(&mut *out, &Err("another job is running".into())),
            Ok(Req::Cancel) => a.stop_jobs(true),
            Ok(Req::Quit) => {
                quitting.store(true, Ordering::SeqCst);
                a.stop_jobs(true);
            }
            Err(_) => break,
        }
    })));
    while !quit.load(Ordering::SeqCst) {
        let req = rx.lock().unwrap().recv();
        match req {
            Ok(Req::Io(io)) => do_io(&mut array, io),
            Ok(Req::Admin(args, mut out)) => {
                let size = array.size();
                let done = admin(&mut array, &args, &mut *out);
                array.stop_jobs(false);
                if array.size() != size {
                    resized(array.size());
                }
                finish(&mut *out, &done);
            }
            Ok(Req::Cancel) => {}
            Ok(Req::Quit) | Err(_) => break,
        }
    }
    array.set_breather(None);
    array.stop_jobs(false);
    let flushed = array.put_away();
    (array, flushed)
}

/// Where the process serving pool `pool` listens for commands: under
/// /run if that can be used, else in the temporary directory.
fn socket_paths(pool: u64) -> [PathBuf; 2] {
    [
        PathBuf::from(format!("/run/mixraid/{pool:016x}.sock")),
        std::env::temp_dir().join(format!("mixraid-{pool:016x}.sock")),
    ]
}

/// Starts taking commands for pool `pool` from other processes, each
/// a line of arguments. Returns the socket's path, to remove at the
/// end.
pub fn listen(pool: u64, to: &Handle) -> std::io::Result<PathBuf> {
    let mut last = None;
    for path in socket_paths(pool) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Whoever served this pool before is gone: its drives were
        // locked, and are ours now.
        let _ = std::fs::remove_file(&path);
        match UnixListener::bind(&path) {
            Ok(listener) => {
                let tx = to.tx.clone();
                std::thread::spawn(move || {
                    for stream in listener.incoming().flatten() {
                        let mut line = String::new();
                        let Ok(read) = stream.try_clone() else { continue };
                        if BufReader::new(read).read_line(&mut line).is_err() {
                            continue;
                        }
                        let args: Vec<String> =
                            line.trim_end_matches('\n').split('\u{1f}').map(str::to_string).collect();
                        let sent = if args[0] == "cancel" {
                            let mut stream = stream;
                            finish(&mut stream, &Ok(()));
                            tx.send(Req::Cancel)
                        } else {
                            tx.send(Req::Admin(args, Box::new(stream)))
                        };
                        if sent.is_err() {
                            break;
                        }
                    }
                });
                return Ok(path);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.expect("two paths were tried"))
}

/// Has the process that serves pool `pool` run a command, copying
/// what it says to `out`. `None` if nothing is serving the pool.
pub fn ask(pool: u64, args: &[String], out: &mut dyn Write) -> Option<Result<(), String>> {
    let mut stream = socket_paths(pool).iter().find_map(|p| UnixStream::connect(p).ok())?;
    if writeln!(stream, "{}", args.join("\u{1f}")).is_err() {
        return Some(Err("the serving process hung up".into()));
    }
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        match line.strip_prefix(STATUS) {
            Some("OK") => return Some(Ok(())),
            Some(status) => {
                let e = status.strip_prefix("ERR ").unwrap_or(status);
                return Some(Err(e.replace('\u{2}', "\n")));
            }
            None => {
                let _ = writeln!(out, "{line}");
            }
        }
    }
    Some(Err("the serving process hung up before the command was done".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::{Policy, Pool};
    use crate::dev::MemDev;
    use crate::layout::{BLOCK, RESERVED_HEAD, RESERVED_TAIL, SLAB};
    use crate::testutil::Rng;
    use std::collections::BTreeMap;

    const B: usize = BLOCK as usize;
    type Devs = Arc<MemDev>;

    fn drive() -> Devs {
        Arc::new(MemDev::new(7 * SLAB + RESERVED_HEAD + RESERVED_TAIL))
    }

    #[test]
    fn a_served_pool_takes_commands_and_requests_together() {
        let devs: Vec<Devs> = (0..5).map(|_| drive()).collect();
        let sizes: Vec<u64> = devs.iter().map(|d| d.size()).collect();
        let id = 0x5e7_0000_0000 | std::process::id() as u64;
        let mut pool = Pool::new(Policy::default(), &sizes).unwrap().with_id(id);
        pool.alloc_log(1).unwrap();
        pool.fill();
        let array = Array::create(pool, devs).unwrap();
        let size = array.size();

        let admin: Admin<Devs> = Box::new(|a, args, out| match args[0].as_str() {
            "hello" => Ok(()),
            "scrub" => {
                let r = a.scrub();
                let _ = writeln!(out, "{} stripes, stopped {}", r.stripes, r.stopped);
                if r.repaired != Default::default() || !r.lost.is_empty() {
                    return Err(format!("{r:?}"));
                }
                Ok(())
            }
            "add" => {
                a.add(drive()).map_err(|e| format!("{e:?}"))?;
                let (moves, widened, made) = a.rebalance(|_| ()).map_err(|e| format!("{e:?}"))?;
                let _ = writeln!(out, "{moves} moved, {widened} widened, {made} made");
                Ok(())
            }
            other => Err(format!("no such command: {other}\nat all")),
        });
        let (handle, inbox) = channel_to_owner();
        let grown = Arc::new(Mutex::new(0u64));
        let owner = {
            let grown = grown.clone();
            std::thread::spawn(move || own(array, inbox, admin, move |size| *grown.lock().unwrap() = size))
        };
        let socket = listen(id, &handle).unwrap();

        // Something to move about, written through the handle.
        let mut rng = Rng::new(7);
        let mut model: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let put = |h: &Handle, model: &mut BTreeMap<u64, Vec<u8>>, rng: &mut Rng, off: u64, len: usize| {
            let mut data = vec![0u8; len];
            rng.fill(&mut data);
            h.write(off, &data).unwrap();
            for (i, blk) in data.chunks(B).enumerate() {
                model.insert(off / BLOCK + i as u64, blk.to_vec());
            }
        };
        for slot in 0..10 {
            put(&handle, &mut model, &mut rng, slot * (size / 10) / (1 << 20) * (1 << 20), 16 << 20);
        }
        handle.flush().unwrap();

        // Writes, flushes and reads from one thread while commands
        // come in from this one.
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (h, stop) = (handle.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut requests = 0u64;
                while !stop.load(Ordering::SeqCst) {
                    if requests >= 600 {
                        // Enough to have met every job; the rest of
                        // the time only costs the test.
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    }
                    let off = rng.below(size / BLOCK - 300) * BLOCK;
                    let len = (1 + rng.below(256) as usize) * B;
                    put(&h, &mut model, &mut rng, off, len);
                    if rng.below(8) == 0 {
                        h.flush().unwrap();
                    }
                    let from = rng.below(size / BLOCK);
                    let (&n, want) = model.range(from..).next().or(model.iter().next()).unwrap();
                    let mut got = vec![0u8; B];
                    h.read(n * BLOCK, &mut got).unwrap();
                    assert!(got == *want, "block {n} while a command runs");
                    requests += 1;
                }
                (model, requests)
            })
        };
        let run = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            let mut out = Vec::new();
            let done = ask(id, &args, &mut out).expect("someone is listening");
            (done, String::from_utf8(out).unwrap())
        };
        assert_eq!(run(&["hello"]), (Ok(()), String::new()));
        let (done, said) = run(&["add"]);
        assert_eq!(done, Ok(()), "{said}");
        assert!(said.contains("moved") && !said.contains("0 widened"), "{said}");
        let (done, said) = run(&["scrub"]);
        assert_eq!(done, Ok(()), "{said}");
        assert!(said.contains("stopped false"), "{said}");
        // An error comes back whole, lines and all.
        assert_eq!(run(&["dance"]).0, Err("no such command: dance\nat all".to_string()));

        stop.store(true, Ordering::SeqCst);
        let (model, requests) = writer.join().unwrap();
        assert!(requests > 20, "only {requests} requests got in");
        let mut got = vec![0u8; B];
        for (n, want) in &model {
            handle.read(n * BLOCK, &mut got).unwrap();
            assert!(got == *want, "block {n}");
        }
        handle.quit();
        let (mut array, flushed) = owner.join().unwrap();
        assert_eq!(flushed, Ok(()));
        assert!(array.size() > size && *grown.lock().unwrap() == array.size());
        assert_eq!(array.stats, Default::default());
        assert_eq!(array.scrub().repaired, Default::default());
        assert_eq!(handle.read(0, &mut got), Err(Error::Stopped));
        assert!(ask(id ^ 1, &["hello".to_string()], &mut Vec::new()).is_none());
        std::fs::remove_file(socket).unwrap();
    }

    #[test]
    fn a_job_gives_up_when_asked() {
        let devs: Vec<Devs> = (0..5).map(|_| drive()).collect();
        let sizes: Vec<u64> = devs.iter().map(|d| d.size()).collect();
        let mut pool = Pool::new(Policy::default(), &sizes).unwrap().with_id(9);
        pool.alloc_log(1).unwrap();
        pool.fill();
        let mut array = Array::create(pool, devs).unwrap();
        let mut data = vec![0u8; 64 << 20];
        Rng::new(8).fill(&mut data);
        array.write(0, &data).unwrap();
        array.flush().unwrap();
        let (seen, tell) = (Arc::new(Mutex::new(String::new())), Arc::new(Mutex::new(None::<Handle>)));
        let admin: Admin<Devs> = {
            let (seen, tell) = (seen.clone(), tell.clone());
            Box::new(move |a, _, _| {
                // The request to stop arrives while the scrub runs.
                tell.lock().unwrap().as_ref().unwrap().cancel();
                let r = a.scrub();
                *seen.lock().unwrap() = format!("{} {}", r.stripes > 0, r.stopped);
                Ok(())
            })
        };
        let (handle, inbox) = channel_to_owner();
        *tell.lock().unwrap() = Some(handle.clone());
        let owner = std::thread::spawn(move || own(array, inbox, admin, |_| ()));
        handle.admin(&["scrub"], Box::new(std::io::sink()));
        // The next job is not stopped by the last one's request.
        handle.admin(&["scrub"], Box::new(std::io::sink()));
        handle.quit();
        let (mut array, _) = owner.join().unwrap();
        assert_eq!(*seen.lock().unwrap(), "false true");
        let whole = array.scrub();
        assert!(whole.stripes > 100 && !whole.stopped);
    }
}

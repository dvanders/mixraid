//! The array as a Linux block device, through the kernel's ublk driver.
//!
//! One queue, one request at a time: each is handed to the thread that
//! owns the array (see `ctl`), which also runs the commands other
//! processes send while the pool is served.

use std::rc::Rc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use libublk::ctrl::{UblkCtrl, UblkCtrlBuilder};
use libublk::io::{BufDescList, UblkDev, UblkIOCtx, UblkQueue};
use libublk::{BufDesc, UblkFlags, UblkIORes};

use crate::array::Array;
use crate::ctl::{self, Admin, Door, Handle};
use crate::dev::Dev;
use crate::layout::BLOCK;

const DEPTH: u16 = 64;
const MAX_IO: u32 = 1 << 20;
/// The most one discard may cover: its length must fit the result.
const MAX_DISCARD: u32 = 1 << 30;

fn handle(q: &UblkQueue, tag: u16, buf: &libublk::helpers::IoBuf<u8>, array: &Handle) -> i32 {
    let iod = q.get_iod(tag);
    let off = iod.start_sector << 9;
    let bytes = (iod.nr_sectors as usize) << 9;
    let op = iod.op_flags & 0xff;
    // A discard carries no data and may be far longer than a buffer.
    if op != libublk::sys::UBLK_IO_OP_DISCARD && bytes > buf.len() {
        return -libc::EINVAL;
    }
    let done = match op {
        libublk::sys::UBLK_IO_OP_DISCARD => array.discard(off, bytes as u64),
        libublk::sys::UBLK_IO_OP_READ => {
            // SAFETY: the buffer belongs to this tag, which this thread
            // is serving, and `bytes` is within it.
            let dst = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr(), bytes) };
            array.read(off, dst)
        }
        libublk::sys::UBLK_IO_OP_WRITE => array.write(off, &buf.as_slice()[..bytes]),
        libublk::sys::UBLK_IO_OP_FLUSH => array.flush(),
        _ => return -libc::EOPNOTSUPP,
    };
    match done {
        Ok(()) => bytes as i32,
        Err(e) => {
            eprintln!("mixraid: request at {off}, {bytes} bytes: {e:?}");
            -libc::EIO
        }
    }
}

fn queue(qid: u16, dev: &UblkDev, array: Handle) {
    let bufs = Rc::new(dev.alloc_queue_io_bufs());
    let handler = {
        let bufs = bufs.clone();
        move |q: &UblkQueue, tag: u16, _io: &UblkIOCtx| {
            let buf = &bufs[tag as usize];
            let res = handle(q, tag, buf, &array);
            q.complete_io_cmd_unified(tag, BufDesc::Slice(buf.as_slice()), Ok(UblkIORes::Result(res)))
                .unwrap();
        }
    };
    match UblkQueue::new(qid, dev)
        .and_then(|q| q.submit_fetch_commands_unified(BufDescList::Slices(Some(&bufs))))
    {
        Ok(q) => q.wait_and_handle_io(handler),
        Err(e) => eprintln!("mixraid: queue {qid} did not start: {e}"),
    }
}

/// Tells the kernel that device `id` has a new size.
fn resize(id: i32, size: u64) {
    if id < 0 {
        return;
    }
    match UblkCtrl::new_simple(id).and_then(|ctrl| ctrl.update_size(size)) {
        Ok(_) => eprintln!("mixraid: /dev/ublkb{id} is {size} bytes now"),
        Err(e) => eprintln!(
            "mixraid: /dev/ublkb{id} keeps its size until it is stopped and served again ({e})"
        ),
    }
}

/// Serves the array as `/dev/ublkbN` until the device is stopped
/// (`mixraid stop N`). Prints the device path once it is there.
/// Commands from other processes are run through `admin`.
pub fn serve<D: Dev + Send + 'static>(array: Array<D>, admin: Admin<D>) -> Result<(), String> {
    let size = array.size();
    let pool = array.pool().id;
    let (to_owner, inbox) = ctl::channel_to_owner();
    let id = Arc::new(AtomicI32::new(-1));
    let owner = {
        let id = id.clone();
        std::thread::spawn(move || {
            ctl::own(array, inbox, admin, move |size| resize(id.load(Ordering::SeqCst), size)).1
        })
    };
    let socket = ctl::listen(pool, &to_owner)
        .inspect_err(|e| eprintln!("mixraid: no commands will be taken while serving: {e}"))
        .ok();
    let ctrl = UblkCtrlBuilder::default()
        .name("mixraid")
        .id(-1)
        .nr_queues(1)
        .depth(DEPTH)
        .io_buf_bytes(MAX_IO)
        .dev_flags(UblkFlags::UBLK_DEV_F_ADD_DEV)
        .build()
        .map_err(|e| format!("cannot create a ublk device: {e}"))?;
    let shift = BLOCK.trailing_zeros() as u8;
    let init = move |dev: &mut UblkDev| {
        dev.set_default_params(size);
        dev.tgt.params.basic.logical_bs_shift = shift;
        dev.tgt.params.basic.physical_bs_shift = shift;
        dev.tgt.params.types |= libublk::sys::UBLK_PARAM_TYPE_DISCARD;
        dev.tgt.params.discard = libublk::sys::ublk_param_discard {
            discard_granularity: BLOCK as u32,
            max_discard_sectors: MAX_DISCARD >> 9,
            max_discard_segments: 1,
            ..Default::default()
        };
        Ok(())
    };
    let door: Door = to_owner.door();
    let q_fn = move |qid, dev: &UblkDev| queue(qid, dev, door.handle());
    let started = move |ctrl: &UblkCtrl| {
        id.store(ctrl.dev_info().dev_id as i32, Ordering::SeqCst);
        println!("{}", ctrl.get_bdev_path());
    };
    let served = ctrl.run_target(init, q_fn, started).map_err(|e| format!("ublk: {e}"));
    to_owner.quit();
    let flushed = owner.join().map_err(|_| "the array's thread died".to_string())?;
    if let Some(path) = socket {
        let _ = std::fs::remove_file(path);
    }
    served?;
    flushed.map_err(|e| format!("final flush: {e:?}"))
}

/// Stops and removes device `id`; its `serve` then returns.
pub fn stop(id: i32) -> Result<(), String> {
    let ctrl = UblkCtrl::new_simple(id).map_err(|e| format!("no ublk device {id}: {e}"))?;
    let _ = ctrl.kill_dev();
    ctrl.del_dev().map_err(|e| format!("cannot remove ublk device {id}: {e}"))?;
    Ok(())
}

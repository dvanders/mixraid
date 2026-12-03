//! P and Q parity over GF(2^8), the code Linux raid6 uses:
//! P = sum of D_i, Q = sum of g^i * D_i, with g = 2 and the field
//! polynomial 0x11d.
//!
//! Parity is computed eight bytes at a time; recovery, which is rare,
//! goes a byte at a time through tables.

const fn tables() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        exp[i] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11d;
        }
        i += 1;
    }
    while i < 512 {
        exp[i] = exp[i - 255];
        i += 1;
    }
    (exp, log)
}

static TABLES: ([u8; 512], [u8; 256]) = tables();

fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        TABLES.0[TABLES.1[a as usize] as usize + TABLES.1[b as usize] as usize]
    }
}

fn inv(a: u8) -> u8 {
    debug_assert!(a != 0);
    TABLES.0[255 - TABLES.1[a as usize] as usize]
}

/// g^i
fn gpow(i: usize) -> u8 {
    TABLES.0[i % 255]
}

fn xor(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d ^= s;
    }
}

/// dst += c * src
fn add_mul(dst: &mut [u8], src: &[u8], c: u8) {
    for (d, &s) in dst.iter_mut().zip(src) {
        *d ^= mul(c, s);
    }
}

/// Most data members a chunk may have: g^i must differ for each.
pub const MAX_DATA: usize = 255;

/// Every byte of the word times g.
fn mul2(v: u64) -> u64 {
    const HIGH: u64 = 0x8080_8080_8080_8080;
    ((v & !HIGH) << 1) ^ (((v & HIGH) >> 7) * 0x1d)
}

/// Computes P, and Q if asked, over the data units, eight bytes at a
/// time. Q by Horner's rule from the last unit down:
/// Q = (..(D_n-1 * g + D_n-2) * g + ..) * g + D_0.
pub fn compute(data: &[&[u8]], p: &mut [u8], q: Option<&mut [u8]>) {
    assert!(data.len() <= MAX_DATA);
    let len = p.len();
    assert!(data.iter().all(|d| d.len() == len));
    let word = |d: &[u8], at: usize| u64::from_le_bytes(d[at..at + 8].try_into().unwrap());
    let words = len / 8 * 8;
    match q {
        None => {
            p.fill(0);
            for d in data {
                xor(p, d);
            }
        }
        Some(q) => {
            assert_eq!(q.len(), len);
            for at in (0..words).step_by(8) {
                let (mut wp, mut wq) = (0u64, 0u64);
                for d in data.iter().rev() {
                    let w = word(d, at);
                    wp ^= w;
                    wq = mul2(wq) ^ w;
                }
                p[at..at + 8].copy_from_slice(&wp.to_le_bytes());
                q[at..at + 8].copy_from_slice(&wq.to_le_bytes());
            }
            for at in words..len {
                let (mut bp, mut bq) = (0u8, 0u8);
                for d in data.iter().rev() {
                    bp ^= d[at];
                    bq = mul(bq, 2) ^ d[at];
                }
                p[at] = bp;
                q[at] = bq;
            }
        }
    }
}

/// The same, a byte at a time through the tables: what `compute` must
/// equal.
#[cfg(test)]
fn compute_plain(data: &[&[u8]], p: &mut [u8], q: &mut [u8]) {
    p.fill(0);
    q.fill(0);
    for (i, d) in data.iter().enumerate() {
        xor(p, d);
        add_mul(q, d, gpow(i));
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct TooManyMissing;

/// Fills in the missing members of one stripe. `slots` is the `k` data
/// units, then P, then Q if `parity` is 2; `None` marks a missing one.
pub fn recover(
    k: usize,
    parity: usize,
    slots: &mut [Option<Vec<u8>>],
) -> Result<(), TooManyMissing> {
    assert!((1..=2).contains(&parity) && (1..=MAX_DATA).contains(&k));
    assert_eq!(slots.len(), k + parity);
    let missing = slots.iter().filter(|s| s.is_none()).count();
    if missing > parity {
        return Err(TooManyMissing);
    }
    if missing == 0 {
        return Ok(());
    }
    let lost: Vec<usize> = (0..k).filter(|&i| slots[i].is_none()).collect();
    let p_ok = slots[k].is_some();
    let q_ok = parity == 2 && slots[k + 1].is_some();

    match lost[..] {
        [] => {}
        [x] if p_ok => {
            let mut d = slots[k].clone().unwrap();
            for i in (0..k).filter(|&i| i != x) {
                xor(&mut d, slots[i].as_ref().unwrap());
            }
            slots[x] = Some(d);
        }
        [x] => {
            // P is the other missing member, so Q must be there.
            debug_assert!(q_ok);
            let mut d = slots[k + 1].clone().unwrap();
            for i in (0..k).filter(|&i| i != x) {
                add_mul(&mut d, slots[i].as_ref().unwrap(), gpow(i));
            }
            let c = inv(gpow(x));
            for b in d.iter_mut() {
                *b = mul(c, *b);
            }
            slots[x] = Some(d);
        }
        [x, y] => {
            // Pxy = Dx + Dy, Qxy = g^x Dx + g^y Dy.
            let mut pxy = slots[k].clone().unwrap();
            let mut qxy = slots[k + 1].clone().unwrap();
            for i in (0..k).filter(|&i| i != x && i != y) {
                let d = slots[i].as_ref().unwrap();
                xor(&mut pxy, d);
                add_mul(&mut qxy, d, gpow(i));
            }
            let gyx = gpow(y - x);
            let denom = inv(gyx ^ 1);
            let a = mul(gyx, denom);
            let b = mul(inv(gpow(x)), denom);
            let dx: Vec<u8> = pxy.iter().zip(&qxy).map(|(&p, &q)| mul(a, p) ^ mul(b, q)).collect();
            xor(&mut pxy, &dx);
            slots[x] = Some(dx);
            slots[y] = Some(pxy);
        }
        _ => unreachable!("more data lost than there is parity"),
    }

    if !p_ok || (parity == 2 && !q_ok) {
        let len = slots[0].as_ref().unwrap().len();
        let mut p = vec![0u8; len];
        let mut q = vec![0u8; len];
        {
            let data: Vec<&[u8]> = slots[..k].iter().map(|s| &s.as_ref().unwrap()[..]).collect();
            compute(&data, &mut p, (parity == 2).then_some(&mut q[..]));
        }
        if !p_ok {
            slots[k] = Some(p);
        }
        if parity == 2 && !q_ok {
            slots[k + 1] = Some(q);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_and_bytes_agree() {
        let mut rng = crate::testutil::Rng::new(5);
        for (n, len) in [(1, 8), (2, 64), (4, 4096), (14, 4096), (5, 37), (3, 7), (255, 16)] {
            let units: Vec<Vec<u8>> = (0..n)
                .map(|_| {
                    let mut u = vec![0u8; len];
                    rng.fill(&mut u);
                    u
                })
                .collect();
            let data: Vec<&[u8]> = units.iter().map(|u| u.as_slice()).collect();
            let (mut p, mut q) = (vec![1u8; len], vec![1u8; len]);
            let (mut pp, mut qq) = (vec![2u8; len], vec![2u8; len]);
            compute(&data, &mut p, Some(&mut q));
            compute_plain(&data, &mut pp, &mut qq);
            assert!(p == pp && q == qq, "{n} units of {len} bytes");
        }
    }
    use crate::testutil::Rng;

    #[test]
    fn field_is_a_field() {
        for a in 1..=255u8 {
            assert_eq!(mul(a, inv(a)), 1);
            assert_eq!(mul(a, 1), a);
        }
        // g generates all 255 non-zero elements.
        let mut seen = [false; 256];
        for i in 0..255 {
            seen[gpow(i) as usize] = true;
        }
        assert_eq!(seen.iter().filter(|&&s| s).count(), 255);
    }

    fn stripe(rng: &mut Rng, k: usize, parity: usize) -> Vec<Vec<u8>> {
        let mut units: Vec<Vec<u8>> = (0..k + parity).map(|_| vec![0u8; 64]).collect();
        for u in &mut units[..k] {
            rng.fill(u);
        }
        let (d, p) = units.split_at_mut(k);
        let data: Vec<&[u8]> = d.iter().map(|v| &v[..]).collect();
        match p {
            [p] => compute(&data, p, None),
            [p, q] => compute(&data, p, Some(q)),
            _ => unreachable!(),
        }
        units
    }

    /// Every way of losing up to `parity` members, for several widths.
    #[test]
    fn recovers_every_loss() {
        let mut rng = Rng::new(1);
        for parity in 1..=2 {
            for k in 1..=7 {
                let good = stripe(&mut rng, k, parity);
                let n = k + parity;
                for a in 0..n {
                    for b in a..n {
                        if parity == 1 && a != b {
                            continue;
                        }
                        let mut slots: Vec<Option<Vec<u8>>> =
                            good.iter().cloned().map(Some).collect();
                        slots[a] = None;
                        slots[b] = None;
                        recover(k, parity, &mut slots).unwrap();
                        let got: Vec<Vec<u8>> = slots.into_iter().map(Option::unwrap).collect();
                        assert_eq!(got, good, "k={k} parity={parity} lost {a},{b}");
                    }
                }
            }
        }
    }

    #[test]
    fn refuses_too_many() {
        let mut rng = Rng::new(2);
        let good = stripe(&mut rng, 4, 2);
        let mut slots: Vec<Option<Vec<u8>>> = good.into_iter().map(Some).collect();
        slots[0] = None;
        slots[2] = None;
        slots[5] = None;
        assert_eq!(recover(4, 2, &mut slots), Err(TooManyMissing));
    }

    #[test]
    fn wide_stripes() {
        let mut rng = Rng::new(3);
        let k = 40;
        let good = stripe(&mut rng, k, 2);
        let mut slots: Vec<Option<Vec<u8>>> = good.iter().cloned().map(Some).collect();
        slots[3] = None;
        slots[39] = None;
        recover(k, 2, &mut slots).unwrap();
        assert_eq!(slots[3].as_ref().unwrap(), &good[3]);
        assert_eq!(slots[39].as_ref().unwrap(), &good[39]);
    }
}

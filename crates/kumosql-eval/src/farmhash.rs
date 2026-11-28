//! FarmHash `Fingerprint64`, the hash behind BigQuery's `FARM_FINGERPRINT`.
//!
//! `FARM_FINGERPRINT(x)` is Google's `util::Fingerprint64` (`farmhashna::Hash64` in
//! <https://github.com/google/farmhash>) of the UTF-8 bytes of a `STRING` or the bytes of a `BYTES`
//! value, reinterpreted as a signed `INT64`. FarmHash's fingerprint functions are frozen: their
//! output never changes between versions or platforms, which is what makes a byte-for-byte port
//! possible. Words are read little-endian whatever the host, as FarmHash's portable path does.

const K0: u64 = 0xc3a5_c85c_97cb_3127;
const K1: u64 = 0xb492_b66f_be98_f273;
const K2: u64 = 0x9ae1_6a3b_2f90_404f;

/// BigQuery's `FARM_FINGERPRINT` of these bytes.
pub fn farm_fingerprint(data: &[u8]) -> i64 {
    fingerprint64(data) as i64
}

/// FarmHash `Fingerprint64` (`farmhashna::Hash64`) of `data`.
pub fn fingerprint64(s: &[u8]) -> u64 {
    let len = s.len();
    if len <= 32 {
        if len <= 16 {
            hash_len_0_to_16(s)
        } else {
            hash_len_17_to_32(s)
        }
    } else if len <= 64 {
        hash_len_33_to_64(s)
    } else {
        hash_long(s)
    }
}

#[inline]
fn fetch64(s: &[u8], at: usize) -> u64 {
    let mut word = [0u8; 8];
    word.copy_from_slice(&s[at..at + 8]);
    u64::from_le_bytes(word)
}

#[inline]
fn fetch32(s: &[u8], at: usize) -> u64 {
    let mut word = [0u8; 4];
    word.copy_from_slice(&s[at..at + 4]);
    u32::from_le_bytes(word) as u64
}

/// FarmHash's `Rotate`: a right rotation.
#[inline]
fn rotate(value: u64, shift: u32) -> u64 {
    value.rotate_right(shift)
}

#[inline]
fn shift_mix(value: u64) -> u64 {
    value ^ (value >> 47)
}

#[inline]
fn hash_len_16_mul(u: u64, v: u64, mul: u64) -> u64 {
    let mut a = (u ^ v).wrapping_mul(mul);
    a ^= a >> 47;
    let mut b = (v ^ a).wrapping_mul(mul);
    b ^= b >> 47;
    b.wrapping_mul(mul)
}

fn hash_len_0_to_16(s: &[u8]) -> u64 {
    let len = s.len();
    if len >= 8 {
        let mul = K2.wrapping_add((len as u64).wrapping_mul(2));
        let a = fetch64(s, 0).wrapping_add(K2);
        let b = fetch64(s, len - 8);
        let c = rotate(b, 37).wrapping_mul(mul).wrapping_add(a);
        let d = rotate(a, 25).wrapping_add(b).wrapping_mul(mul);
        return hash_len_16_mul(c, d, mul);
    }
    if len >= 4 {
        let mul = K2.wrapping_add((len as u64).wrapping_mul(2));
        let a = fetch32(s, 0);
        return hash_len_16_mul((len as u64).wrapping_add(a << 3), fetch32(s, len - 4), mul);
    }
    if len > 0 {
        let a = s[0] as u32;
        let b = s[len >> 1] as u32;
        let c = s[len - 1] as u32;
        let y = a.wrapping_add(b << 8);
        let z = (len as u32).wrapping_add(c << 2);
        return shift_mix((y as u64).wrapping_mul(K2) ^ (z as u64).wrapping_mul(K0))
            .wrapping_mul(K2);
    }
    K2
}

fn hash_len_17_to_32(s: &[u8]) -> u64 {
    let len = s.len();
    let mul = K2.wrapping_add((len as u64).wrapping_mul(2));
    let a = fetch64(s, 0).wrapping_mul(K1);
    let b = fetch64(s, 8);
    let c = fetch64(s, len - 8).wrapping_mul(mul);
    let d = fetch64(s, len - 16).wrapping_mul(K2);
    hash_len_16_mul(
        rotate(a.wrapping_add(b), 43)
            .wrapping_add(rotate(c, 30))
            .wrapping_add(d),
        a.wrapping_add(rotate(b.wrapping_add(K2), 18))
            .wrapping_add(c),
        mul,
    )
}

fn hash_len_33_to_64(s: &[u8]) -> u64 {
    let len = s.len();
    let mul = K2.wrapping_add((len as u64).wrapping_mul(2));
    let a = fetch64(s, 0).wrapping_mul(K2);
    let b = fetch64(s, 8);
    let c = fetch64(s, len - 8).wrapping_mul(mul);
    let d = fetch64(s, len - 16).wrapping_mul(K2);
    let y = rotate(a.wrapping_add(b), 43)
        .wrapping_add(rotate(c, 30))
        .wrapping_add(d);
    let z = hash_len_16_mul(
        y,
        a.wrapping_add(rotate(b.wrapping_add(K2), 18))
            .wrapping_add(c),
        mul,
    );
    let e = fetch64(s, 16).wrapping_mul(mul);
    let f = fetch64(s, 24);
    let g = y.wrapping_add(fetch64(s, len - 32)).wrapping_mul(mul);
    let h = z.wrapping_add(fetch64(s, len - 24)).wrapping_mul(mul);
    hash_len_16_mul(
        rotate(e.wrapping_add(f), 43)
            .wrapping_add(rotate(g, 30))
            .wrapping_add(h),
        e.wrapping_add(rotate(f.wrapping_add(a), 18))
            .wrapping_add(g),
        mul,
    )
}

/// A 16-byte hash of 32 bytes and two seeds ("quick and dirty").
#[inline]
fn weak_hash_len_32_with_seeds(s: &[u8], at: usize, a: u64, b: u64) -> (u64, u64) {
    let w = fetch64(s, at);
    let x = fetch64(s, at + 8);
    let y = fetch64(s, at + 16);
    let z = fetch64(s, at + 24);
    let mut a = a.wrapping_add(w);
    let mut b = rotate(b.wrapping_add(a).wrapping_add(z), 21);
    let c = a;
    a = a.wrapping_add(x).wrapping_add(y);
    b = b.wrapping_add(rotate(a, 44));
    (a.wrapping_add(z), b.wrapping_add(c))
}

fn hash_long(s: &[u8]) -> u64 {
    const SEED: u64 = 81;
    let len = s.len();
    let mut x = SEED;
    let mut y = SEED.wrapping_mul(K1).wrapping_add(113);
    let mut z = shift_mix(y.wrapping_mul(K2).wrapping_add(113)).wrapping_mul(K2);
    let mut v = (0u64, 0u64);
    let mut w = (0u64, 0u64);
    x = x.wrapping_mul(K2).wrapping_add(fetch64(s, 0));

    // 64-byte blocks until 1 to 64 bytes are left; the last 64 bytes are then hashed once more.
    let end = ((len - 1) / 64) * 64;
    let last64 = len - 64;
    let mut at = 0;
    loop {
        x = rotate(
            x.wrapping_add(y)
                .wrapping_add(v.0)
                .wrapping_add(fetch64(s, at + 8)),
            37,
        )
        .wrapping_mul(K1);
        y = rotate(y.wrapping_add(v.1).wrapping_add(fetch64(s, at + 48)), 42).wrapping_mul(K1);
        x ^= w.1;
        y = y.wrapping_add(v.0).wrapping_add(fetch64(s, at + 40));
        z = rotate(z.wrapping_add(w.0), 33).wrapping_mul(K1);
        v = weak_hash_len_32_with_seeds(s, at, v.1.wrapping_mul(K1), x.wrapping_add(w.0));
        w = weak_hash_len_32_with_seeds(
            s,
            at + 32,
            z.wrapping_add(w.1),
            y.wrapping_add(fetch64(s, at + 16)),
        );
        std::mem::swap(&mut z, &mut x);
        at += 64;
        if at == end {
            break;
        }
    }
    let mul = K1.wrapping_add((z & 0xff) << 1);
    let at = last64;
    w.0 = w.0.wrapping_add(((len - 1) & 63) as u64);
    v.0 = v.0.wrapping_add(w.0);
    w.0 = w.0.wrapping_add(v.0);
    x = rotate(
        x.wrapping_add(y)
            .wrapping_add(v.0)
            .wrapping_add(fetch64(s, at + 8)),
        37,
    )
    .wrapping_mul(mul);
    y = rotate(y.wrapping_add(v.1).wrapping_add(fetch64(s, at + 48)), 42).wrapping_mul(mul);
    x ^= w.1.wrapping_mul(9);
    y = y
        .wrapping_add(v.0.wrapping_mul(9))
        .wrapping_add(fetch64(s, at + 40));
    z = rotate(z.wrapping_add(w.0), 33).wrapping_mul(mul);
    v = weak_hash_len_32_with_seeds(s, at, v.1.wrapping_mul(mul), x.wrapping_add(w.0));
    w = weak_hash_len_32_with_seeds(
        s,
        at + 32,
        z.wrapping_add(w.1),
        y.wrapping_add(fetch64(s, at + 16)),
    );
    std::mem::swap(&mut z, &mut x);
    hash_len_16_mul(
        hash_len_16_mul(v.0, w.0, mul)
            .wrapping_add(shift_mix(y).wrapping_mul(K0))
            .wrapping_add(z),
        hash_len_16_mul(v.1, w.1, mul).wrapping_add(x),
        mul,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BigQuery's own documented results: `FARM_FINGERPRINT(CONCAT(CAST(x AS STRING), y,
    /// CAST(z AS STRING)))` over (1, "foo", true), (2, "apple", false), (3, "", true), and the
    /// empty string (whose fingerprint is FarmHash's constant k2).
    #[test]
    fn bigquery_documented_vectors() {
        assert_eq!(farm_fingerprint(b""), -7286425919675154353);
        assert_eq!(farm_fingerprint(b"1footrue"), -1541654101129638711);
        assert_eq!(farm_fingerprint(b"2applefalse"), 2794438866806483259);
        assert_eq!(farm_fingerprint(b"3true"), -4880158226897771312);
        assert_eq!(farm_fingerprint(b"foo"), 6150913649986995171);
    }

    /// Every length class of the algorithm (0, 1-3, 4-7, 8-16, 17-32, 33-64, over 64), UTF-8 text
    /// and raw bytes. Lengths that are not a multiple of 64 agree with an independent port (the
    /// `farmhash` crate); for 128, 192, ... bytes that crate runs one 64-byte block more than
    /// Google's C++ reference (`(len - 1) / 64` blocks), and the reference is followed here.
    #[test]
    fn vectors_for_every_length_class() {
        let cases: [(&[u8], i64); 12] = [
            (b"a", -5528939962900187677),
            (b"abc", 2640714258260161385),
            (b"abcd", 1897425971756105985),
            (b"hello", -5436999610281751320),
            (b"abcdefgh", -78300442537744119),
            (b"Hello, World!", -7088417547276900286),
            (
                b"The quick brown fox jumps over the lazy dog",
                -6071270166956912332,
            ),
            ("日本語のテキスト".as_bytes(), 3319086538622314836),
            ("Ünïcödé ✓ 🚀".as_bytes(), -2163688181185027900),
            (&[0u8], -4728684028706075820),
            (
                &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
                -4920561954712641764,
            ),
            (&[0xff; 33], 3588858039430584141),
        ];
        for (data, expected) in cases {
            assert_eq!(farm_fingerprint(data), expected, "{data:?}");
        }
        let alphabet: Vec<u8> = (0..100).map(|i| b'a' + (i % 26) as u8).collect();
        assert_eq!(farm_fingerprint(&alphabet), -3110835528467311390);
        assert_eq!(
            farm_fingerprint("KumoSQL ".repeat(40).as_bytes()),
            6995334840851106896
        );
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(farm_fingerprint(&all), 5291657088564336415);
    }

    #[test]
    fn every_length_up_to_a_few_blocks_is_stable_and_distinct() {
        let data: Vec<u8> = (0..400u32).map(|i| (i * 31 % 251) as u8).collect();
        let mut seen = std::collections::BTreeSet::new();
        for len in 0..=data.len() {
            let h = fingerprint64(&data[..len]);
            // the same bytes at an odd address hash the same (words are read byte by byte, little-endian)
            let mut shifted = vec![0u8; len + 1];
            shifted[1..].copy_from_slice(&data[..len]);
            assert_eq!(h, fingerprint64(&shifted[1..]));
            assert!(seen.insert(h), "collision at length {len}");
        }
    }
}

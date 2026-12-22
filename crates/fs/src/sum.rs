//! XXH64, the checksum of every block

const A: u64 = 0x9E37_79B1_85EB_CA87;
const B: u64 = 0xC2B2_AE3D_27D4_EB4F;
const C: u64 = 0x1656_67B1_9E37_79F9;
const D: u64 = 0x85EB_CA77_C2B2_AE63;
const E: u64 = 0x27D4_EB2F_1656_67C5;

fn round(sum: u64, word: u64) -> u64 {
    sum.wrapping_add(word.wrapping_mul(B)).rotate_left(31).wrapping_mul(A)
}

pub fn sum(data: &[u8]) -> u64 {
    let (stripes, rest) = data.as_chunks::<32>();
    let mut h = if stripes.is_empty() {
        E
    } else {
        let mut all = [A.wrapping_add(B), B, 0, 0u64.wrapping_sub(A)];
        for stripe in stripes {
            for (sum, word) in all.iter_mut().zip(stripe.as_chunks::<8>().0) {
                *sum = round(*sum, u64::from_le_bytes(*word));
            }
        }
        let mixed = [1, 7, 12, 18].iter().zip(all).fold(0u64, |h, (&n, sum)| h.wrapping_add(sum.rotate_left(n)));
        all.iter().fold(mixed, |h, &sum| (h ^ round(0, sum)).wrapping_mul(A).wrapping_add(D))
    };
    h = h.wrapping_add(data.len() as u64);
    let (words, rest) = rest.as_chunks::<8>();
    for word in words {
        h = (h ^ round(0, u64::from_le_bytes(*word))).rotate_left(27).wrapping_mul(A).wrapping_add(D);
    }
    let (halves, rest) = rest.as_chunks::<4>();
    for half in halves {
        h = (h ^ (u32::from_le_bytes(*half) as u64).wrapping_mul(A)).rotate_left(23).wrapping_mul(B).wrapping_add(C);
    }
    for &b in rest {
        h = (h ^ (b as u64).wrapping_mul(E)).rotate_left(11).wrapping_mul(A);
    }
    h = (h ^ h >> 33).wrapping_mul(B);
    h = (h ^ h >> 29).wrapping_mul(C);
    h ^ h >> 32
}

#[cfg(test)]
mod tests {
    /// The values that other implementations give
    #[test]
    fn known_sums() {
        assert_eq!(super::sum(b""), 0xEF46_DB37_51D8_E999);
        assert_eq!(super::sum(b"a"), 0xD24E_C4F1_A98C_6E5B);
        assert_eq!(super::sum(b"abc"), 0x44BC_2CF5_AD77_0999);
        assert_eq!(super::sum(b"Nobody inspects the spammish repetition"), 0xFBCE_A83C_8A37_8BF1);
    }
}

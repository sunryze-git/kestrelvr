//! CPace with the ristretto255 group and SHA-512, as draft-irtf-cfrg-cpace-21
//! sections 7 and 8.3 define it, in the initiator-responder setting, with
//! the key confirmation of section 10.4 (protocol.md section 9.3).

use curve25519_dalek::ristretto::{CompressedRistretto, RistrettoPoint};
use curve25519_dalek::scalar::Scalar;
use curve25519_dalek::traits::Identity;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha512};
use zeroize::Zeroizing;

/// `G_Ristretto255.DSI`.
const DSI: &[u8] = b"CPaceRistretto255";

/// SHA-512 input block size, `H.s_in_bytes`.
const HASH_BLOCK: usize = 128;

pub(crate) const SHARE_LEN: usize = 32;
pub(crate) const TAG_LEN: usize = 64;

/// The intermediate session key `ISK`.
pub(crate) type Isk = Zeroizing<[u8; 64]>;

/// Why a run aborted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Abort {
    /// The peer's share is not a ristretto255 encoding.
    Undecodable,
    /// `K` is the identity element.
    Identity,
}

/// One party's secret scalar and public share.
pub(crate) struct Party {
    scalar: Zeroizing<Scalar>,
    share: [u8; SHARE_LEN],
}

impl Party {
    /// Samples a scalar and computes the share for `prs`, `ci` and `sid`.
    pub(crate) fn new(prs: &[u8], ci: &[u8], sid: &[u8]) -> Result<Self, getrandom::Error> {
        let mut bytes = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *bytes)?;
        // Clears the bits above `group_size_bits`, 252 (section 8.3).
        bytes[31] &= 0x0f;
        Ok(Self::with_scalar(
            prs,
            ci,
            sid,
            Scalar::from_bytes_mod_order(*bytes),
        ))
    }

    fn with_scalar(prs: &[u8], ci: &[u8], sid: &[u8], scalar: Scalar) -> Self {
        let share = (scalar * generator(prs, ci, sid)).compress().to_bytes();
        Self {
            scalar: Zeroizing::new(scalar),
            share,
        }
    }

    pub(crate) fn share(&self) -> &[u8; SHARE_LEN] {
        &self.share
    }

    /// `K = scalar_mult_vfy(y, peer)`.
    fn shared_point(&self, peer: &[u8; SHARE_LEN]) -> Result<[u8; 32], Abort> {
        let point = CompressedRistretto(*peer)
            .decompress()
            .ok_or(Abort::Undecodable)?;
        let k = *self.scalar * point;
        if k == RistrettoPoint::identity() {
            return Err(Abort::Identity);
        }
        Ok(k.compress().to_bytes())
    }

    /// `ISK` from the peer's share, with `ya` and `yb` the initiator's and
    /// the responder's shares and `ada` and `adb` their associated data.
    pub(crate) fn isk(
        &self,
        peer: &[u8; SHARE_LEN],
        sid: &[u8],
        (ya, ada): (&[u8], &[u8]),
        (yb, adb): (&[u8], &[u8]),
    ) -> Result<Isk, Abort> {
        let k = Zeroizing::new(self.shared_point(peer)?);
        let mut hash = Sha512::new();
        hash.update(lv_cat(&[&[DSI, b"_ISK"].concat(), sid, &*k]));
        hash.update(lv_cat(&[ya, ada]));
        hash.update(lv_cat(&[yb, adb]));
        Ok(Zeroizing::new(hash.finalize().into()))
    }
}

/// The key confirmation tag of a party whose share was `y` with
/// associated data `ad`.
pub(crate) fn confirmation(isk: &Isk, sid: &[u8], y: &[u8], ad: &[u8]) -> [u8; TAG_LEN] {
    let mut mac = confirmation_mac(isk, sid);
    mac.update(&lv_cat(&[y, ad]));
    mac.finalize().into_bytes().into()
}

/// Checks a peer's confirmation tag in constant time.
pub(crate) fn verify_confirmation(isk: &Isk, sid: &[u8], y: &[u8], ad: &[u8], tag: &[u8]) -> bool {
    let mut mac = confirmation_mac(isk, sid);
    mac.update(&lv_cat(&[y, ad]));
    mac.verify_slice(tag).is_ok()
}

fn confirmation_mac(isk: &Isk, sid: &[u8]) -> Hmac<Sha512> {
    let mac_key = Zeroizing::<[u8; 64]>::new(
        Sha512::new()
            .chain_update(b"CPaceMac")
            .chain_update(sid)
            .chain_update(**isk)
            .finalize()
            .into(),
    );
    Hmac::<Sha512>::new_from_slice(&*mac_key).expect("HMAC takes keys of any length")
}

fn generator(prs: &[u8], ci: &[u8], sid: &[u8]) -> RistrettoPoint {
    let hash = Zeroizing::<[u8; 64]>::new(Sha512::digest(&*generator_string(prs, ci, sid)).into());
    RistrettoPoint::from_uniform_bytes(&hash)
}

fn generator_string(prs: &[u8], ci: &[u8], sid: &[u8]) -> Zeroizing<Vec<u8>> {
    let zpad = HASH_BLOCK.saturating_sub(1 + prepended_len(prs) + prepended_len(DSI));
    Zeroizing::new(lv_cat(&[DSI, prs, &vec![0; zpad], ci, sid]))
}

/// Length of `prepend_len(data)`: the data and one LEB128 byte per seven
/// bits of its length.
fn prepended_len(data: &[u8]) -> usize {
    let length_bits = data.len().bit_width();
    data.len() + length_bits.div_ceil(7).max(1) as usize
}

/// Appends `data` with its length in LEB128 in front.
fn prepend_len(out: &mut Vec<u8>, data: &[u8]) {
    let mut len = data.len();
    loop {
        let low = u8::try_from(len & 0x7f).expect("seven bits");
        len >>= 7;
        if len == 0 {
            out.push(low);
            break;
        }
        out.push(low | 0x80);
    }
    out.extend_from_slice(data);
}

fn lv_cat(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        prepend_len(&mut out, part);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        let digits: String = text.split_whitespace().collect();
        (0..digits.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).unwrap())
            .collect()
    }

    fn array<const N: usize>(text: &str) -> [u8; N] {
        hex(text).try_into().unwrap()
    }

    // Appendix B.3 of draft-irtf-cfrg-cpace-21.
    const PRS: &[u8] = b"Password";
    const CI: &[u8] = b"\x0bA_initiator\x0bB_responder";
    const SID: &str = "7e4b4791d6a8ef019b936c79fb7f2c57";
    const YA_SCALAR: &str = "da3d23700a9e5699258aef94dc060dfda5ebb61f02a5ea77fad53f4ff0976d08";
    const YB_SCALAR: &str = "d2316b454718c35362d83d69df6320f38578ed5984651435e2949762d900b80d";

    fn parties() -> (Party, Party) {
        let sid = hex(SID);
        let scalar = |text| Scalar::from_canonical_bytes(array(text)).unwrap();
        (
            Party::with_scalar(PRS, CI, &sid, scalar(YA_SCALAR)),
            Party::with_scalar(PRS, CI, &sid, scalar(YB_SCALAR)),
        )
    }

    #[test]
    fn string_helpers_match_appendix_a() {
        let mut out = Vec::new();
        prepend_len(&mut out, &(0..128).collect::<Vec<u8>>());
        assert_eq!(out[..3], [0x80, 0x01, 0x00]);
        assert_eq!(out.len(), 130);
        assert_eq!(
            lv_cat(&[b"1234", b"5", b"", b"678"]),
            hex("043132333401350003363738")
        );
    }

    #[test]
    fn generator_matches_b_3_1() {
        let sid = hex(SID);
        assert_eq!(
            *generator_string(PRS, CI, &sid),
            hex("11435061636552697374726574746f3235350850617373776f726464
                 00000000000000000000000000000000000000000000000000000000
                 00000000000000000000000000000000000000000000000000000000
                 00000000000000000000000000000000000000000000000000000000
                 00000000000000000000000000000000180b415f696e69746961746f
                 720b425f726573706f6e646572107e4b4791d6a8ef019b936c79fb7f
                 2c57")
        );
        assert_eq!(
            generator(PRS, CI, &sid).compress().to_bytes(),
            array("222b6b195fe84b1652badb6f6a3ae3d24341e7306967f0b8115b40d5698c7e56")
        );
    }

    #[test]
    fn shares_and_isk_match_b_3_2_to_b_3_5() {
        let sid = hex(SID);
        let (a, b) = parties();
        assert_eq!(
            *a.share(),
            array("d6bac480f2c386c394efc7c47adb9925dcd2630b64f240c50f8d0eec482b9157")
        );
        assert_eq!(
            *b.share(),
            array("3ea7e0b19560d7c0b0f5734f63b955286dfa8232b5ebe63324e2d9e7433f7258")
        );
        let k = array("80b69a8a76457ab6a4d7f887a4bf6b55a2f80ac19c333f917a05fc9887c8b40f");
        assert_eq!(a.shared_point(b.share()), Ok(k));
        assert_eq!(b.shared_point(a.share()), Ok(k));
        let initiator = (&a.share()[..], &b"ADa"[..]);
        let responder = (&b.share()[..], &b"ADb"[..]);
        let expected = hex("b69effbf61b51d56401c0f65601abe428de8206feaaf0e32198896dc
             ae7b35cd2b38950a39dfd5d4a79164614c2984f7daa460b588c1e80c
             3fa2068af7900447");
        let isk_a = a.isk(b.share(), &sid, initiator, responder).unwrap();
        let isk_b = b.isk(a.share(), &sid, initiator, responder).unwrap();
        assert_eq!(isk_a[..], expected);
        assert_eq!(isk_b[..], expected);
    }

    #[test]
    fn scalar_mult_vfy_matches_b_3_10_and_b_3_11() {
        let s = Scalar::from_canonical_bytes(array(
            "7cd0e075fa7955ba52c02759a6c90dbbfc10e6d40aea8d283e407d88cf538a05",
        ))
        .unwrap();
        let party = Party {
            scalar: Zeroizing::new(s),
            share: [0; 32],
        };
        assert_eq!(
            party.shared_point(&array(
                "2c3c6b8c4f3800e7aef6864025b4ed79bd599117e427c41bd47d93d654b4a51c"
            )),
            Ok(array(
                "7c13645fe790a468f62c39beb7388e541d8405d1ade69d1778c5fe3e7f6b600e"
            ))
        );
        assert_eq!(
            party.shared_point(&array(
                "2b3c6b8c4f3800e7aef6864025b4ed79bd599117e427c41bd47d93d654b4a51c"
            )),
            Err(Abort::Undecodable)
        );
        assert_eq!(party.shared_point(&[0; 32]), Err(Abort::Identity));
    }

    #[test]
    fn invalid_shares_abort_a_run() {
        let (a, b) = parties();
        let initiator = (&a.share()[..], &b""[..]);
        for bad in [[0; 32], [0xff; 32]] {
            assert!(a.isk(&bad, b"", initiator, (&bad, b"")).is_err());
            assert!(b.isk(&bad, b"", (&bad, b""), initiator).is_err());
        }
    }

    #[test]
    fn confirmation_tags_need_the_same_isk() {
        let (a, b) = parties();
        let (ya, yb) = (a.share(), b.share());
        let isk = a.isk(yb, b"", (ya, b""), (yb, b"")).unwrap();
        let ta = confirmation(&isk, b"", ya, b"");
        assert!(verify_confirmation(&isk, b"", ya, b"", &ta));
        assert!(!verify_confirmation(&isk, b"", yb, b"", &ta));
        let other = Zeroizing::new([7; 64]);
        assert!(!verify_confirmation(&other, b"", ya, b"", &ta));
        assert!(!verify_confirmation(&isk, b"", ya, b"", &ta[..63]));
    }

    #[test]
    fn different_passwords_give_different_keys() {
        let a = Party::new(b"123456", b"ci", b"").unwrap();
        let b = Party::new(b"123457", b"ci", b"").unwrap();
        let ends = |peer: &Party, own: &Party, initiator: bool| {
            let (ya, yb) = if initiator {
                (own.share(), peer.share())
            } else {
                (peer.share(), own.share())
            };
            own.isk(peer.share(), b"", (ya, b""), (yb, b"")).unwrap()
        };
        assert_ne!(*ends(&b, &a, true), *ends(&a, &b, false));
    }
}

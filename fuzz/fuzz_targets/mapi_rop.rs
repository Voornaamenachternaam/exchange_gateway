#![no_main]

use exchange_gateway::mapi::rops::{Buf, RopHeader, RopHeader4, decode_every_rop_body};
use libfuzzer_sys::fuzz_target;

// Fuzz ROP (Remote Operation) decoding — a custom, untrusted binary-input
// path. Fail-closed: decoding must never panic on attacker-controlled bytes;
// every length is bounds-checked.
//
// `decode_every_rop_body` drives EVERY ROP request decoder the `Execute`
// dispatcher uses (at the body offsets a real frame can present), so a
// mutation reaches a specific command's decoder regardless of which RopId byte
// the input happens to start with. The table lives in `mapi::rops` so the
// junk-parameter regression test executes the same decoders; `mapi::rops::
// tests::mapi_rop_fuzz_target_covers_every_dispatched_decoder` keeps it in
// sync with `handler.rs`.
fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }

    // Try decoding common scalar types from arbitrary positions.
    let mut buf = Buf::new(data);
    let _ = buf.take_u8();
    let _ = buf.take_u16_le();
    let _ = buf.take_u32_le();
    let _ = buf.take_u64_le();
    let _ = buf.remaining();

    // Header variants (2- and 4-byte ROP frames) from a fresh reader.
    let mut header = Buf::new(data);
    let _ = RopHeader::decode(&mut header);
    let mut header4 = Buf::new(data);
    let _ = RopHeader4::decode(&mut header4);

    decode_every_rop_body(data);
});

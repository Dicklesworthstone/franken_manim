//! Public complex readout and matrix animation through compact FMTL and PNG.

#[path = "support/native_complex_readouts.rs"]
mod native_complex_readouts;

#[test]
fn complex_readouts_replay_identically_at_every_worker_count() {
    let witness = native_complex_readouts::verify().expect("native complex readout witness");
    assert_eq!(witness.frames, 30);
    assert_ne!(witness.first, witness.last);
}

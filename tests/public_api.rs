//! The public library is also consumed outside the Totality binary.
#[test]
fn timed_provenance_diagnostics_are_public() {
    // Keep the external import, not just an internal call from the same module.
    let text = "An ordinary README paragraph.";
    let (detected, _time) = totality::provenance::detect_timed(text);
    assert_eq!(detected, totality::provenance::detect(text));
}

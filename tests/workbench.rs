#[test]
fn only_a_single_tab_identity_is_accepted() {
    for reply in ["missing", "multiple", "changed", "14", "14 16 18", "14 16\n18 22"] {
        assert!(parse_target(reply).is_err());
    }
    assert_eq!(parse_target("14 16\n").unwrap(), WorkbenchTab { window: 14, tab: 16 });
    assert_ne!(parse_target("14 16").unwrap(), parse_target("14 18").unwrap());
}

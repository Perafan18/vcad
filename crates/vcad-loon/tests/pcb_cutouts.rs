use vcad_loon::eval_vcad;

#[test]
fn circular_cutouts_survive_board_construction() {
    let doc = eval_vcad(
        r#"#[
        [ecad-cutout-circle 5 6 2.8]
        [EcadComponent "T1" "test" "" 0 0 0]
        [EcadBoard 0 0 30 30 0 1.6 4]
        [EcadCutoutCircle 20 15 3]
    ]"#,
        None,
    )
    .unwrap();
    let pcb = doc.pcb.unwrap();
    let rings = &pcb.outline.cutouts;
    assert_eq!(rings.len(), 2);
    assert_eq!(rings[0].len(), 64);
    for p in &rings[0] {
        assert!(((p.x - 5.).hypot(p.y - 6.) - 1.4).abs() < 1e-9);
    }
    assert!((rings[1][0].x - 21.5).abs() < 1e-9);
    assert!(pcb.vias.is_empty());
}

#[test]
fn fails_closed_on_invalid_cutout() {
    for source in ["#[[EcadCutoutCircle 1 2 0]]", "#[[EcadCutoutCircle 1 2 3]]"] {
        assert!(eval_vcad(source, None)
            .unwrap_err()
            .contains("EcadCutoutCircle"));
    }
}

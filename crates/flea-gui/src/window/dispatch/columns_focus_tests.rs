//! Columns focus mode hides the Places rail and folder columns so image/file previews fill the window.
use super::previewtypes_tests::{file, local, open_at, pump};
use gpui::{px, size, TestAppContext};

#[gpui::test]
fn columns_focus_hides_rail_and_folders_and_navigates_with_left_right_and_escape(
    cx: &mut TestAppContext,
) {
    let (shell, cx) = open_at(cx, "/photos", Some(14.));
    // Normalize the test fixture's partial settings JSON onto defaults, matching production Launch.
    shell.update(cx, |shell, _| {
        let merged = flea::uistate::patched(&shell.launch.settings.data, &flea::jsondoc::Json::Obj(Vec::new()))
            .unwrap();
        shell.launch.settings.data = merged;
    });
    let rows = vec![
        file("a.jpg", "image-jpeg", "JPEG image", 0o100644),
        file("b.jpg", "image-jpeg", "JPEG image", 0o100644),
    ];
    super::test_shell::land(&shell, cx, "/photos", rows, 1);
    let _lines = local(&shell, cx, "/photos");
    cx.simulate_resize(size(px(1400.), px(900.)));
    pump(cx);

    let (before_active, before_rail, before_preview_w) = cx.update(|window, cx| {
        let s = shell.read(cx);
        let geom = s.geometry(window);
        let pw = s.selection_preview(0).unwrap().read(cx).width;
        (s.columns_focus_active(), geom.rail.width, pw)
    });
    assert!(!before_active, "focus mode starts off");
    assert!(before_rail > 0., "Places rail starts visible");
    assert!(
        before_preview_w < 1000.,
        "preview starts sharing space with folder columns: {before_preview_w}"
    );

    // Toggle focus mode on via Ctrl+Shift+B.
    cx.simulate_keystrokes("ctrl-shift-b");
    pump(cx);

    let (active, rail, pane_x, pane_w, preview_w, focused_layout) = cx.update(|window, cx| {
        let s = shell.read(cx);
        let geom = s.geometry(window);
        let preview = s.selection_preview(0).unwrap().read(cx);
        (
            s.columns_focus_active(),
            geom.rail.width,
            geom.panes[0].x,
            geom.panes[0].width,
            preview.width,
            preview.focused_layout,
        )
    });
    assert!(active, "Ctrl+Shift+B turns Columns focus mode on");
    assert_eq!(rail, 0., "Places rail is hidden in focus mode");
    assert_eq!(pane_x, 0., "pane starts at x = 0");
    assert_eq!(pane_w, 1400., "pane spans full viewport width");
    assert_eq!(preview_w, 1400., "preview spans full viewport width");
    assert!(focused_layout, "SelectionPreview enters focused_layout");

    // Right and Left step to next/previous photo in focus mode.
    assert_eq!(shell.read_with(cx, |s, _| s.panes[0].as_ref().unwrap().pane.cursor), 0);
    cx.simulate_keystrokes("right");
    pump(cx);
    assert_eq!(
        shell.read_with(cx, |s, _| s.panes[0].as_ref().unwrap().pane.cursor),
        1,
        "Right advances to next image in focus mode"
    );
    cx.simulate_keystrokes("left");
    pump(cx);
    assert_eq!(
        shell.read_with(cx, |s, _| s.panes[0].as_ref().unwrap().pane.cursor),
        0,
        "Left returns to previous image in focus mode"
    );

    // Escape exits focus mode and restores the rail and folder columns.
    cx.simulate_keystrokes("escape");
    pump(cx);
    let (after_active, after_rail, after_preview_w) = cx.update(|window, cx| {
        let s = shell.read(cx);
        let geom = s.geometry(window);
        let pw = s.selection_preview(0).unwrap().read(cx).width;
        (s.columns_focus_active(), geom.rail.width, pw)
    });
    assert!(!after_active, "Escape restores folder columns");
    assert!(after_rail > 0., "Places rail returns after Escape");
    assert!(
        after_preview_w < 1000.,
        "preview returns to column width after Escape: {after_preview_w}"
    );
}

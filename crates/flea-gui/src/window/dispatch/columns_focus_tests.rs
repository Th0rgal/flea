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

#[gpui::test]
fn inline_image_edit_rotate_and_crop_work_in_columns_focus_mode(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let tmp = std::env::temp_dir().join(format!(
        "flea-inline-edit-ui-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let img_path = tmp.join("sample.jpg");
    image::RgbImage::from_pixel(320, 192, image::Rgb([100, 150, 200]))
        .save(&img_path)
        .unwrap();
    let dir = tmp.to_string_lossy().into_owned();

    let (shell, cx) = open_at(cx, &dir, Some(14.));
    shell.update(cx, |shell, _| {
        let merged = flea::uistate::patched(
            &shell.launch.settings.data,
            &flea::jsondoc::Json::Obj(Vec::new()),
        )
        .unwrap();
        shell.launch.settings.data = merged;
    });
    let meta_stat = std::fs::metadata(&img_path).unwrap();
    let mut row = file("sample.jpg", "image-jpeg", "JPEG image", 0o100644);
    row.size = meta_stat.len();
    super::test_shell::land(&shell, cx, &dir, vec![row], 1);
    let _lines = local(&shell, cx, &dir);
    cx.simulate_resize(size(px(1200.), px(800.)));

    // Wait for fast preview / sharp decode to populate frame.image.
    for _ in 0..20 {
        pump(cx);
        let ready = shell.read_with(cx, |s, cx| {
            s.selection_preview(0)
                .is_some_and(|p| p.read(cx).can_edit_image())
        });
        if ready {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        shell.read_with(cx, |s, cx| s.selection_preview(0).unwrap().read(cx).can_edit_image()),
        "editable local JPEG enables inline edit actions"
    );

    // Enter Columns focus mode.
    cx.simulate_keystrokes("ctrl-shift-b");
    pump(cx);
    assert!(shell.read_with(cx, |s, _| s.columns_focus_active()));

    // Zoom in with `+`, verify zoomed state, and reset with Escape (without leaving focus mode).
    cx.simulate_keystrokes("+");
    pump(cx);
    assert!(
        shell.read_with(cx, |s, cx| s.selection_preview(0).unwrap().read(cx).zoom.is_zoomed()),
        "+ zooms image in"
    );
    cx.simulate_keystrokes("escape");
    pump(cx);
    assert!(
        !shell.read_with(cx, |s, cx| s.selection_preview(0).unwrap().read(cx).zoom.is_zoomed()),
        "Escape resets zoom to 1.0x"
    );
    assert!(
        shell.read_with(cx, |s, _| s.columns_focus_active()),
        "Resetting zoom with Escape keeps Columns focus mode active"
    );

    // Rotate right with `]`.
    cx.simulate_keystrokes("]");
    for _ in 0..30 {
        pump(cx);
        let busy = shell.read_with(cx, |s, cx| s.selection_preview(0).unwrap().read(cx).edit.busy);
        if !busy {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(
        crate::g2::quick_look_overlay::turbo_jpeg::read_upright_dims(&img_path),
        Some((192, 320)),
        "] rotates JPEG 90 degrees clockwise on disk"
    );

    // Enter crop mode with Shift+C; Escape cancels crop WITHOUT leaving focus mode.
    cx.simulate_keystrokes("shift-c->C");
    pump(cx);
    assert!(
        shell.read_with(cx, |s, cx| s.selection_preview(0).unwrap().read(cx).is_cropping()),
        "Shift+C enters crop mode"
    );
    cx.simulate_keystrokes("escape");
    pump(cx);
    assert!(
        !shell.read_with(cx, |s, cx| s.selection_preview(0).unwrap().read(cx).is_cropping()),
        "Escape cancels crop mode"
    );
    assert!(
        shell.read_with(cx, |s, _| s.columns_focus_active()),
        "Cancelling crop mode with Escape keeps Columns focus mode active"
    );

    // Enter crop mode again and press Shift+Enter to save a cropped copy.
    cx.simulate_keystrokes("shift-c->C");
    pump(cx);
    cx.simulate_keystrokes("shift-enter");
    for _ in 0..30 {
        pump(cx);
        let busy = shell.read_with(cx, |s, cx| s.selection_preview(0).unwrap().read(cx).edit.busy);
        if !busy {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let copy_path = tmp.join("sample-crop.jpg");
    assert!(copy_path.is_file(), "Shift+Enter saves a sibling -crop copy");
    let copy_dims = crate::g2::quick_look_overlay::turbo_jpeg::read_upright_dims(&copy_path)
        .expect("cropped copy is valid JPEG");
    assert!(
        copy_dims.0 < 192 && copy_dims.1 < 320,
        "cropped copy is smaller than rotated original: {copy_dims:?}"
    );
    assert_eq!(
        crate::g2::quick_look_overlay::turbo_jpeg::read_upright_dims(&img_path),
        Some((192, 320)),
        "original stays untouched on Save Copy"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

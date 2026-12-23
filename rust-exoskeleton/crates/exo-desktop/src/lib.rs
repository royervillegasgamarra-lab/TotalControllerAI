//! Windows UIA-first observation (`uiautomation-rs` + `microsoft/UFO²` COM patterns),
//! GPU/DXGI screen capture (`xcap`) with ROI & Set-of-Mark (`ShowUI`/`UI-TARS`),
//! Per-Monitor DPI v2 awareness, UIPI elevation detection, and persistent `Esc×2` + Mouse-Opposition watchdog.

pub mod actions;
pub mod browser;
pub mod capture;
mod clipboard;
pub mod confirm;
pub mod dpi_win32;
#[cfg(target_os = "linux")]
mod esc_linux;
pub mod killswitch;
#[cfg(all(test, target_os = "linux"))]
mod linux_screen_tests;
pub mod ocr;
#[cfg(any(windows, target_os = "linux"))]
pub mod orb_loop;
pub mod orb_state;
#[cfg(windows)]
pub mod orb_window;
#[cfg(target_os = "linux")]
#[path = "orb_linux.rs"]
pub mod orb_window;
#[cfg(target_os = "linux")]
mod orb_x11;
pub mod overlay;
pub mod overlay_sdf;
pub mod platform;
pub mod uia;

pub fn crate_ready() -> String {
    format!("{}:exo-desktop:ready", exo_core::ENGINE_NAME)
}

#[cfg(test)]
mod tests {
    use xcap::image::{Rgba, RgbaImage};

    use crate::actions::{
        DesktopAction, DesktopMode, denormalize_coord, dispatch_action,
        dispatch_action_with_governance, parse_hotkey_tokens,
    };
    use crate::capture::{
        compute_dhash_64, draw_som_box, format_dhash, hamming_distance_dhash, parse_roi_csv,
    };
    use crate::dpi_win32::normalize_coord;
    use crate::killswitch::{DoubleEscDetector, KillSwitch, cursor_opposed};

    #[test]
    fn normalizes_and_denormalizes_coordinates_0_1000() {
        assert_eq!(normalize_coord(0, 0, 1920), 0);
        assert_eq!(normalize_coord(960, 0, 1920), 500);
        assert_eq!(normalize_coord(1920, 0, 1920), 1000);
        assert_eq!(denormalize_coord(500, 0, 1920), 960);
        assert_eq!(denormalize_coord(1000, 0, 1920), 1920);
    }

    #[test]
    fn dhash_hamming_and_som_overlay_work_in_pure_rust() {
        let mut img_a = RgbaImage::new(80, 60);
        for (x, y, px) in img_a.enumerate_pixels_mut() {
            let v = ((x * 7 + y * 3) % 255) as u8;
            *px = Rgba([v, v, v, 255]);
        }
        let mut img_b = img_a.clone();
        for (x, _y, px) in img_b.enumerate_pixels_mut() {
            let v = if x < 40 { 240 } else { 10 };
            *px = Rgba([v, v, v, 255]);
        }

        let ha = format_dhash(compute_dhash_64(&img_a));
        let hb = format_dhash(compute_dhash_64(&img_b));
        assert_eq!(hamming_distance_dhash(&ha, &ha), Some(0));
        assert!(hamming_distance_dhash(&ha, &hb).unwrap_or(0) > 8);

        assert!(draw_som_box(&mut img_a, 10, 15, 30, 20, 1));
        let roi = parse_roi_csv("10,20,300,200").expect("valid roi");
        assert_eq!(roi.w, 300);
    }

    #[test]
    fn double_esc_and_mouse_opposition_detectors_trigger_accurately() {
        let mut det = DoubleEscDetector::new(800);
        assert!(!det.on_escape_ms(1000));
        assert!(!det.on_escape_ms(2000));
        assert!(det.on_escape_ms(2500));
        assert!(!det.on_escape_ms(2600));

        assert!(!cursor_opposed(500, 500, 520, 515, 45));
        assert!(cursor_opposed(500, 500, 560, 500, 45));
    }

    #[test]
    fn desktop_modes_enforce_dry_run_guide_background_intent_digest_and_kill_switch() {
        let ks = KillSwitch::new_inactive();

        let click = DesktopAction::Click {
            x: 500,
            y: 500,
            button: "left".to_string(),
            normalized: true,
        };

        let dry = dispatch_action(DesktopMode::DryRun, click.clone(), &ks).expect("dry-run");
        assert!(!dry.executed);
        assert_eq!(dry.intent_digest.len(), 64);

        // Guide mode returns target hint without injecting OS events
        let guide = dispatch_action(DesktopMode::Guide, click.clone(), &ks).expect("guide");
        assert!(!guide.executed);
        assert!(guide.guide_hint.is_some());

        // Background mode rejects raw mouse clicks
        assert!(dispatch_action(DesktopMode::Background, click, &ks).is_err());
        // ... and anything that takes the focus away from the user
        for stealing in [
            DesktopAction::Focus {
                title: "zz-no-window".to_string(),
            },
            DesktopAction::Open {
                target: "zz-nothing".to_string(),
            },
            DesktopAction::UiaPattern {
                target_ref: "e999".to_string(),
                op: "focus".to_string(),
                value: None,
            },
        ] {
            let err = dispatch_action(DesktopMode::Background, stealing, &ks).expect_err("focus");
            assert!(err.to_string().contains("Background mode forbids"), "{err}");
        }

        // Mismatched intent_digest on Background/Drive is blocked by Constitutional Governance
        let uia_act = DesktopAction::UiaPattern {
            target_ref: "e999".to_string(),
            op: "invoke".to_string(),
            value: None,
        };
        let bad_digest = dispatch_action_with_governance(
            DesktopMode::Background,
            uia_act,
            &ks,
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
            false,
        );
        assert!(bad_digest.is_err());

        ks.trigger_abort();
        let aborted = dispatch_action(
            DesktopMode::DryRun,
            DesktopAction::Hotkey {
                keys: "ctrl+c".to_string(),
            },
            &ks,
        );
        assert!(aborted.is_err());
    }

    #[test]
    fn hotkey_parser_validates_combos() {
        let parsed = parse_hotkey_tokens("ctrl+shift+k").expect("valid combo");
        assert_eq!(parsed.len(), 3);
        assert!(parse_hotkey_tokens("invalid_key_xyz").is_err());
    }

    #[test]
    fn persisted_uia_snapshot_roundtrips_within_ttl_and_expires_after_60s() {
        use crate::uia::{
            CachedUiaTarget, UIA_SNAPSHOT_TTL_MS, load_uia_snapshot_from_file,
            save_uia_snapshot_to_file,
        };
        use std::collections::HashMap;

        let tmp = std::env::temp_dir().join(format!("exo_uia_snap_{}.json", std::process::id()));
        let mut map = HashMap::new();
        map.insert(
            "e1".to_string(),
            CachedUiaTarget {
                ref_id: "e1".to_string(),
                index: 1,
                hwnd: 12345,
                runtime_id: vec![42, 1],
                control_type: "Button".to_string(),
                name: "Submit".to_string(),
                automation_id: Some("btnSubmit".to_string()),
                patterns: vec!["invoke".to_string()],
                x: 400,
                y: 300,
                w: 80,
                h: 32,
                norm_x: 208,
                norm_y: 277,
            },
        );

        save_uia_snapshot_to_file(&tmp, 12345, &map, 100_000);
        let fresh = load_uia_snapshot_from_file(&tmp, 145_000, UIA_SNAPSHOT_TTL_MS)
            .expect("within 60s TTL");
        assert_eq!(fresh.0, 100_000);
        assert_eq!(fresh.1.get("e1").map(|t| t.name.as_str()), Some("Submit"));

        // Expired at +60,001 ms
        assert!(load_uia_snapshot_from_file(&tmp, 160_001, UIA_SNAPSHOT_TTL_MS).is_none());
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn base64_and_freefall_macro_sequence_governance_work() {
        use crate::capture::encode_base64;

        assert_eq!(encode_base64(b"hello"), "aGVsbG8=");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");

        let ks = KillSwitch::new_inactive();
        let macro_act = DesktopAction::Sequence {
            steps: vec![
                DesktopAction::Wait { ms: 10 },
                DesktopAction::Hotkey {
                    keys: "ctrl+s".to_string(),
                },
                DesktopAction::Drag {
                    from_x: 100,
                    from_y: 100,
                    to_x: 300,
                    to_y: 250,
                    button: "left".to_string(),
                    normalized: false,
                    duration_ms: 120,
                },
            ],
        };
        let dry = dispatch_action(DesktopMode::DryRun, macro_act.clone(), &ks).expect("dry macro");
        assert!(!dry.executed);
        assert_eq!(dry.intent_digest.len(), 64);

        // Background mode blocks sequences containing Drive-only actions (`Hotkey`/`Drag`)
        assert!(dispatch_action(DesktopMode::Background, macro_act, &ks).is_err());

        // Background mode permits Wait-only sequence
        let bg_ok = dispatch_action(
            DesktopMode::Background,
            DesktopAction::Sequence {
                steps: vec![
                    DesktopAction::Wait { ms: 10 },
                    DesktopAction::Highlight {
                        x: 100,
                        y: 100,
                        w: 40,
                        h: 40,
                        duration_ms: 250,
                        normalized: false,
                    },
                ],
            },
            &ks,
        )
        .expect("bg wait+highlight");
        assert!(bg_ok.executed);

        // OCR text matcher picks exact match first, then shortest specific substring
        let sample_ocr = vec![
            crate::ocr::OcrTarget {
                ref_id: "o1".to_string(),
                index: 1,
                text: "Export Scene As GLB".to_string(),
                x: 10,
                y: 10,
                w: 120,
                h: 20,
                center_x: 70,
                center_y: 20,
                norm_x: 36,
                norm_y: 18,
            },
            crate::ocr::OcrTarget {
                ref_id: "o2".to_string(),
                index: 2,
                text: "Export".to_string(),
                x: 200,
                y: 10,
                w: 60,
                h: 20,
                center_x: 230,
                center_y: 20,
                norm_x: 119,
                norm_y: 18,
            },
        ];
        let matched = crate::ocr::match_text_in_targets(&sample_ocr, "export").expect("ocr match");
        assert_eq!(matched.ref_id, "o2");
    }

    #[test]
    fn phase2_cross_platform_tesseract_tsv_and_atspi_parsers_work() {
        use crate::dpi_win32::{VirtualScreen, WindowBounds, WindowInfo};
        use crate::platform::{parse_atspi_nodes_json, parse_tesseract_tsv};

        let vs = VirtualScreen {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let tsv = "\
level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext
5\t1\t1\t1\t1\t1\t100\t200\t60\t20\t95.5\tSave
5\t1\t1\t1\t1\t2\t170\t200\t50\t20\t93.0\tFile
5\t1\t1\t1\t2\t1\t100\t260\t80\t22\t96.0\tCancel
";
        let ocr = parse_tesseract_tsv(tsv, 0, 0, vs);
        assert_eq!(ocr.len(), 2);
        assert_eq!(ocr[0].ref_id, "o1");
        assert_eq!(ocr[0].text, "Save File");
        assert_eq!(ocr[0].w, 120);
        assert_eq!(ocr[1].ref_id, "o2");
        assert_eq!(ocr[1].text, "Cancel");

        let win = WindowInfo {
            hwnd: 77,
            pid: 1234,
            process: "firefox".to_string(),
            title: "Demo".to_string(),
            active: true,
            minimized: false,
            requires_elevation: false,
            bounds: WindowBounds {
                x: 0,
                y: 0,
                w: 1280,
                h: 720,
            },
        };
        let atspi_json = r#"[
            {"role":"push button","name":"Submit","patterns":["invoke"],"enabled":true,"x":100,"y":100,"w":80,"h":30,"path_indices":[0,1,2]}
        ]"#;
        let nodes = parse_atspi_nodes_json(atspi_json, &win, vs, 20);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].0.ref_id, "e1");
        assert_eq!(nodes[0].0.name, "Submit");
        assert_eq!(nodes[0].1.runtime_id, vec![0, 1, 2]);
    }

    #[test]
    fn phase5_neural_orb_v3_sdf_premultiplied_alpha_states_thrust_and_ram_arc_work() {
        use crate::overlay_sdf::{
            ORB_BUF_BYTES, ORB_DIM, OrbRenderParams, OrbState, PixelOrder, ram_pressure_rgb,
            render_orb_frame,
        };

        let mut buf = Box::new([0u8; ORB_BUF_BYTES]);
        let all_states = [
            OrbState::Idle,
            OrbState::Thinking,
            OrbState::CodeAst,
            OrbState::DesktopAct,
            OrbState::BrowserCdp,
            OrbState::Sculpt3D,
            OrbState::SelfEvolve,
            OrbState::Alert,
            OrbState::Reading,
            OrbState::Compiling,
            OrbState::Testing,
            OrbState::Executing,
            OrbState::Waiting,
            OrbState::Done,
        ];

        for (idx, &state) in all_states.iter().enumerate() {
            let order = if idx % 2 == 0 {
                PixelOrder::BgraPremul
            } else {
                PixelOrder::RgbaPremul
            };
            render_orb_frame(
                &mut buf,
                &OrbRenderParams {
                    state,
                    phase: 1.2 + idx as f32 * 0.4,
                    vel_x: if state == OrbState::DesktopAct {
                        12.0
                    } else {
                        0.0
                    },
                    vel_y: 0.0,
                    ram_used_pct: 62.0,
                    visibility: 1.0,
                    work_energy: if state == OrbState::Idle { 0.0 } else { 0.9 },
                    reach_x: 0.0,
                    reach_y: 0.0,
                    impact_pulse: 0.0,
                    progress: (state == OrbState::Testing).then_some(0.6),
                    order,
                },
            );

            // Every single pixel MUST satisfy strict premultiplied alpha bounds (c0,c1,c2 <= a)
            for px in buf.as_chunks::<4>().0 {
                let a = px[3];
                assert!(px[0] <= a, "channel 0 exceeded alpha in state {state:?}");
                assert!(px[1] <= a, "channel 1 exceeded alpha in state {state:?}");
                assert!(px[2] <= a, "channel 2 exceeded alpha in state {state:?}");
            }

            // Corners must be 100% transparent (no square bounding box artifact)
            assert_eq!(buf[3], 0);
            assert_eq!(buf[ORB_BUF_BYTES - 1], 0);

            // Center core pixel must have strong alpha and luminance
            let center_idx = ((ORB_DIM / 2) * ORB_DIM + (ORB_DIM / 2)) * 4;
            assert!(buf[center_idx + 3] >= 200);
        }

        // Verify outer red/RAM circle is 100% removed in Idle (perimeter at r=68.5 is transparent)
        render_orb_frame(
            &mut buf,
            &OrbRenderParams {
                state: OrbState::Idle,
                phase: 0.2,
                visibility: 1.0,
                work_energy: 0.0,
                order: PixelOrder::RgbaPremul,
                ..OrbRenderParams::default()
            },
        );
        let top_ring_alpha = buf[(3 * ORB_DIM + (ORB_DIM / 2)) * 4 + 3];
        assert_eq!(top_ring_alpha, 0, "outer circle ring must be removed");

        // Verify auto-hide (visibility = 0.0) renders a 100% zeroed transparent buffer
        render_orb_frame(
            &mut buf,
            &OrbRenderParams {
                state: OrbState::Idle,
                phase: 0.2,
                visibility: 0.0,
                work_energy: 0.0,
                order: PixelOrder::RgbaPremul,
                ..OrbRenderParams::default()
            },
        );
        assert!(buf.iter().all(|&b| b == 0));

        // Verify kinetic wave-hands stretch outward toward +X reach direction when working
        render_orb_frame(
            &mut buf,
            &OrbRenderParams {
                state: OrbState::CodeAst,
                phase: 0.5,
                visibility: 1.0,
                work_energy: 1.0,
                reach_x: 1.0,
                reach_y: 0.0,
                order: PixelOrder::RgbaPremul,
                ..OrbRenderParams::default()
            },
        );
        let y_mid = ORB_DIM / 2;
        let mut right_hand_sum = 0u64;
        let mut left_back_sum = 0u64;
        for dy in -14_i32..=14 {
            let py = (y_mid as i32 + dy) as usize;
            for dx in 46..68usize {
                right_hand_sum += buf[(py * ORB_DIM + (y_mid + dx)) * 4 + 3] as u64;
                left_back_sum += buf[(py * ORB_DIM + (y_mid - dx)) * 4 + 3] as u64;
            }
        }
        assert!(
            right_hand_sum > left_back_sum * 2,
            "kinetic wave-hands should reach toward +X target ({right_hand_sum} vs {left_back_sum})"
        );

        // Verify directional thrust tail renders behind velocity (+X glide -> stronger alpha on left side)
        render_orb_frame(
            &mut buf,
            &OrbRenderParams {
                state: OrbState::DesktopAct,
                phase: 0.5,
                vel_x: 16.0,
                vel_y: 0.0,
                visibility: 1.0,
                work_energy: 0.85,
                reach_x: 0.0,
                reach_y: 0.0,
                order: PixelOrder::RgbaPremul,
                ..OrbRenderParams::default()
            },
        );
        let left_tail_alpha = buf[(y_mid * ORB_DIM + (y_mid - 38)) * 4 + 3];
        let right_front_alpha = buf[(y_mid * ORB_DIM + (y_mid + 38)) * 4 + 3];
        assert!(left_tail_alpha > right_front_alpha);

        // Verify RAM pressure arc color thresholds: green (<70%), amber (70-85%), red (>85%)
        let green = ram_pressure_rgb(55.0);
        let amber = ram_pressure_rgb(78.0);
        let red = ram_pressure_rgb(92.0);
        assert!(green[1] > green[0] && green[1] > green[2]);
        assert!(amber[0] > 0.9 && amber[1] > 0.5);
        assert!(red[0] > 0.9 && red[1] < 0.3);
    }

    #[test]
    fn v31_fast_jpeg_2x2_stitcher_and_sweep_capture_governance_work() {
        use crate::capture::{encode_fast_inline_jpeg, stitch_2x2_contact_grid_jpeg};

        let mut f1 = RgbaImage::new(640, 360);
        for (x, y, px) in f1.enumerate_pixels_mut() {
            *px = Rgba([(x % 255) as u8, (y % 255) as u8, 120, 255]);
        }
        let mut f2 = f1.clone();
        for (_, _, px) in f2.enumerate_pixels_mut() {
            px.0[2] = 220;
        }

        // Fast JPEG encoder produces compact valid JPEG (Base64 starts with "/9j/" == 0xFF 0xD8 0xFF)
        let (b64_single, len_single) =
            encode_fast_inline_jpeg(&f1, 768, 78).expect("fast jpeg encode");
        assert!(b64_single.starts_with("/9j/"), "expected JPEG SOI header");
        assert!(len_single > 400 && len_single < 80_000);

        // 2x2 contact grid stitcher composes 4 views cleanly with 2px dividers
        let frames = vec![f1.clone(), f2.clone(), f1, f2];
        let (b64_grid, len_grid, gw, gh) =
            stitch_2x2_contact_grid_jpeg(&frames, 320).expect("2x2 stitch");
        assert!(
            b64_grid.starts_with("/9j/"),
            "expected JPEG grid SOI header"
        );
        assert!(len_grid > 1_000);
        assert_eq!(gw, 320 * 2 + 2);
        assert_eq!(gh, 180 * 2 + 2);

        // SweepCapture dry-run mints 64-char intentDigest without moving cursor; Background blocks it
        let ks = KillSwitch::new_inactive();
        let sweep = DesktopAction::SweepCapture {
            x: Some(500),
            y: Some(500),
            button: "middle".to_string(),
            sweep_dx: 160,
            sweep_dy: 0,
            views: 4,
            settle_ms: 100,
            normalized: true,
            window_title: None,
            max_width: 768,
        };
        let dry = dispatch_action(DesktopMode::DryRun, sweep.clone(), &ks).expect("dry sweep");
        assert!(!dry.executed);
        assert_eq!(dry.intent_digest.len(), 64);
        assert!(dispatch_action(DesktopMode::Background, sweep, &ks).is_err());
    }

    #[test]
    fn block3_multimonitor_alignment_snap_rects_and_clipboard_winmanage_governance_work() {
        use crate::actions::resolve_xy_in_bounds;
        use crate::dpi_win32::{
            VirtualScreen, active_normalized_bounds, clear_capture_surface, compute_snap_rect,
            record_capture_surface,
        };

        // Multi-monitor capture surface alignment: secondary display at x=1920..3840
        let secondary = VirtualScreen {
            x: 1920,
            y: 0,
            w: 1920,
            h: 1080,
        };
        record_capture_surface(secondary);
        assert_eq!(active_normalized_bounds(), secondary);
        assert_eq!(
            resolve_xy_in_bounds(500, 500, true, active_normalized_bounds()),
            (2880, 540)
        );
        // Window-local capture surface alignment
        let blender_win = VirtualScreen {
            x: 100,
            y: 80,
            w: 1200,
            h: 800,
        };
        record_capture_surface(blender_win);
        assert_eq!(
            resolve_xy_in_bounds(500, 500, true, active_normalized_bounds()),
            (700, 480)
        );
        clear_capture_surface();

        // Deterministic window snap geometry
        assert_eq!(
            compute_snap_rect("snap-left", secondary, 800, 600),
            Some((1920, 0, 960, 1080))
        );
        assert_eq!(
            compute_snap_rect("snap-right", secondary, 800, 600),
            Some((2880, 0, 960, 1080))
        );
        assert_eq!(
            compute_snap_rect("center", secondary, 800, 600),
            Some((2480, 240, 800, 600))
        );
        assert_eq!(compute_snap_rect("unknown", secondary, 800, 600), None);

        // Governance & validation for new actions (DryRun / Background)
        let ks = KillSwitch::new_inactive();
        let bad_win = DesktopAction::WindowManage {
            title: Some("Notepad".to_string()),
            op: "invalid-op".to_string(),
            x: None,
            y: None,
            w: None,
            h: None,
            normalized: false,
        };
        assert!(dispatch_action(DesktopMode::DryRun, bad_win, &ks).is_err());

        let good_win = DesktopAction::WindowManage {
            title: Some("Blender".to_string()),
            op: "snap-left".to_string(),
            x: None,
            y: None,
            w: None,
            h: None,
            normalized: false,
        };
        let dry_win = dispatch_action(DesktopMode::DryRun, good_win, &ks).expect("dry win");
        assert!(!dry_win.executed);
        assert_eq!(dry_win.intent_digest.len(), 64);

        // PasteText is Drive-only (blocked in Background), whereas ClipboardWrite is Background-safe
        let paste = DesktopAction::PasteText {
            text: "print('hello')".to_string(),
        };
        assert!(dispatch_action(DesktopMode::Background, paste, &ks).is_err());
        let cb_write = DesktopAction::ClipboardWrite {
            text: "tca-test".to_string(),
        };
        assert!(dispatch_action(DesktopMode::DryRun, cb_write, &ks).is_ok());
    }

    #[test]
    fn orb_v33_in_flight_lifecycle_multimonitor_standoff_and_impact_ripple_work() {
        use crate::dpi_win32::VirtualScreen;
        use crate::overlay::{
            compute_impact_envelope, compute_standoff_goal, compute_target_reach, orb_begin_work,
            orb_in_flight_count,
        };
        use crate::overlay_sdf::{
            ORB_BUF_BYTES, ORB_DIM, OrbRenderParams, OrbState, PixelOrder, render_orb_frame,
        };

        // 1. In-flight RAII guard tracks nested work and cleans up reliably on finish & drop
        let base = orb_in_flight_count();
        {
            let g1 = orb_begin_work(OrbState::Sculpt3D, Some((400, 300)));
            assert_eq!(orb_in_flight_count(), base + 1);
            {
                let g2 = orb_begin_work(OrbState::DesktopAct, Some((420, 320)));
                assert_eq!(orb_in_flight_count(), base + 2);
                g2.finish(OrbState::Idle, "", 400);
                assert_eq!(orb_in_flight_count(), base + 1);
            }
            // g1 dropped automatically without explicit finish
            drop(g1);
        }
        assert_eq!(orb_in_flight_count(), base);

        // 2. Multi-monitor standoff works even on negative-coordinate secondary displays
        let left_and_primary = VirtualScreen {
            x: -1920,
            y: 0,
            w: 3840,
            h: 1080,
        };
        let dim = ORB_DIM as i32;
        let (gx, gy) = compute_standoff_goal(-960, 540, 960.0, 540.0, left_and_primary, dim);
        // Orb must stay on the left monitor (negative X), offset ~54 px toward +X, NOT covering (-960, 540)
        assert!(gx < 0.0, "expected orb on negative-X monitor, got gx={gx}");
        let center_x = gx + (dim as f32) * 0.5;
        let center_y = gy + (dim as f32) * 0.5;
        let dist = ((center_x - (-960.0)).hypot(center_y - 540.0)).round();
        assert!(
            (48.0..=60.0).contains(&dist),
            "expected ~54px standoff from target, got {dist}"
        );

        // 3. Target reach points directly from orb center toward target (-X direction)
        let (rx, ry) = compute_target_reach(gx, gy, -960, 540, dim);
        assert!(
            rx < -0.95 && ry.abs() < 0.15,
            "expected reach toward -X, got ({rx},{ry})"
        );

        // 4. Impact shockwave envelope decays smoothly over 340 ms and renders valid premultiplied alpha
        assert!((compute_impact_envelope(1_000, 1_000) - 1.0).abs() < 1e-4);
        assert!(compute_impact_envelope(1_170, 1_000) > 0.2);
        assert_eq!(compute_impact_envelope(1_340, 1_000), 0.0);

        let mut buf_plain = Box::new([0u8; ORB_BUF_BYTES]);
        let mut buf_impact = Box::new([0u8; ORB_BUF_BYTES]);
        render_orb_frame(
            &mut buf_plain,
            &OrbRenderParams {
                state: OrbState::DesktopAct,
                phase: 1.0,
                visibility: 1.0,
                work_energy: 0.9,
                reach_x: rx,
                reach_y: ry,
                impact_pulse: 0.0,
                order: PixelOrder::BgraPremul,
                ..OrbRenderParams::default()
            },
        );
        render_orb_frame(
            &mut buf_impact,
            &OrbRenderParams {
                state: OrbState::DesktopAct,
                phase: 1.0,
                visibility: 1.0,
                work_energy: 0.9,
                reach_x: rx,
                reach_y: ry,
                impact_pulse: 0.75,
                order: PixelOrder::BgraPremul,
                ..OrbRenderParams::default()
            },
        );
        let sum_plain: u64 = buf_plain
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[3] as u64)
            .sum();
        let sum_impact: u64 = buf_impact
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[3] as u64)
            .sum();
        assert!(
            sum_impact > sum_plain,
            "impact shockwave should visibly boost energy ({sum_impact} vs {sum_plain})"
        );
        for px in buf_impact.as_chunks::<4>().0 {
            let a = px[3];
            assert!(px[0] <= a && px[1] <= a && px[2] <= a);
        }
        assert_eq!(buf_impact[3], 0);
        assert_eq!(buf_impact[ORB_BUF_BYTES - 1], 0);
    }
}

//! Windows UIA-first observation (`uiautomation-rs` + `microsoft/UFO²` COM patterns),
//! GPU/DXGI screen capture (`xcap`) with ROI & Set-of-Mark (`ShowUI`/`UI-TARS`),
//! Per-Monitor DPI v2 awareness, UIPI elevation detection, and persistent `Esc×2` + Mouse-Opposition watchdog.

pub mod actions;
pub mod browser;
pub mod capture;
pub mod dpi_win32;
pub mod killswitch;
pub mod ocr;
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

        // Verify directional thrust tail renders behind velocity (+X glide -> stronger alpha on left side)
        render_orb_frame(
            &mut buf,
            &OrbRenderParams {
                state: OrbState::DesktopAct,
                phase: 0.5,
                vel_x: 16.0,
                vel_y: 0.0,
                ram_used_pct: 50.0,
                order: PixelOrder::RgbaPremul,
            },
        );
        let y_mid = ORB_DIM / 2;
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
}

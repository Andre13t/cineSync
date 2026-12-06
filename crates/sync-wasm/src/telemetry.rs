use std::collections::VecDeque;
use wasm_bindgen::JsCast;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement};

/// Render the real-time sync drift oscilloscope (ms) in minimalist monochrome grayscale.
pub fn draw_oscilloscope(
    canvas: &HtmlCanvasElement,
    history: &VecDeque<f64>,
    deadband_ms: f64,
    current_rate: f64,
) {
    let Ok(Some(ctx_val)) = canvas.get_context("2d") else {
        return;
    };
    let Ok(ctx) = ctx_val.dyn_into::<CanvasRenderingContext2d>() else {
        return;
    };

    let w = canvas.width() as f64;
    let h = canvas.height() as f64;
    let mid_y = h * 0.5;
    let max_ms = 120.0; // ±120ms vertical scale

    // Matte obsidian background
    ctx.set_fill_style_str("#070707");
    ctx.fill_rect(0.0, 0.0, w, h);

    // Deadband corridor (±deadband_ms) in subtle frosted gray
    let band_h = (deadband_ms / max_ms) * (h * 0.5);
    ctx.set_fill_style_str("rgba(255, 255, 255, 0.07)");
    ctx.fill_rect(0.0, mid_y - band_h, w, band_h * 2.0);

    // Horizontal reference lines (+60ms, 0ms, -60ms)
    ctx.set_stroke_style_str("rgba(255, 255, 255, 0.1)");
    ctx.set_line_width(1.0);
    for &ms in &[-60.0, 0.0, 60.0] {
        let y = mid_y - (ms / max_ms) * (h * 0.5);
        ctx.begin_path();
        ctx.move_to(0.0, y);
        ctx.line_to(w, y);
        ctx.stroke();
    }

    // Center 0ms axis
    ctx.set_stroke_style_str("rgba(255, 255, 255, 0.32)");
    ctx.begin_path();
    ctx.move_to(0.0, mid_y);
    ctx.line_to(w, mid_y);
    ctx.stroke();

    // Scale labels
    ctx.set_fill_style_str("#6e6e6e");
    ctx.set_font("10px monospace");
    ctx.set_text_align("left");
    let _ = ctx.fill_text("+120ms", 6.0, 12.0);
    let _ = ctx.fill_text("0ms", 6.0, mid_y - 3.0);
    let _ = ctx.fill_text("-120ms", 6.0, h - 5.0);

    if history.len() >= 2 {
        let last = *history.back().unwrap_or(&0.0);
        let stroke_color = if last.abs() <= deadband_ms {
            "#ffffff"
        } else if last.abs() <= 100.0 {
            "#bdbdbd"
        } else {
            "#8a8a8a"
        };

        ctx.set_stroke_style_str(stroke_color);
        ctx.set_line_width(1.8);
        ctx.begin_path();

        let n = history.len();
        let step_x = w / (n.saturating_sub(1).max(1)) as f64;
        for (i, &drift) in history.iter().enumerate() {
            let x = i as f64 * step_x;
            let clamped = drift.clamp(-max_ms, max_ms);
            let y = mid_y - (clamped / max_ms) * (h * 0.48);
            if i == 0 {
                ctx.move_to(x, y);
            } else {
                ctx.line_to(x, y);
            }
        }
        ctx.stroke();

        // Right-aligned live readout
        ctx.set_fill_style_str("#f2f2f2");
        ctx.set_text_align("right");
        ctx.set_font("bold 11px monospace");
        let _ = ctx.fill_text(
            &format!("{:+.1}ms | {:.3}x", last, current_rate),
            w - 8.0,
            14.0,
        );
    }
}

/// Render a minimalist monochrome 60fps deterministic audiovisual calibration slate in WASM.
///
/// The pendulum bar crosses dead-center at every integer second accompanied by a high-contrast
/// white flash + 1kHz WebAudio click.
pub fn draw_calibration_pattern(
    canvas: &HtmlCanvasElement,
    media_ms: f64,
    is_playing: bool,
    personal_offset_ms: f64,
    clock_unc_ms: f64,
    peer_count: usize,
) {
    let Ok(Some(ctx_val)) = canvas.get_context("2d") else {
        return;
    };
    let Ok(ctx) = ctx_val.dyn_into::<CanvasRenderingContext2d>() else {
        return;
    };

    let w = canvas.width() as f64;
    let h = canvas.height() as f64;

    let sec_total = (media_ms / 1000.0).max(0.0);
    let frac = sec_total.fract();
    let is_flash = is_playing && frac < 0.085;

    // Matte black background with high-contrast charcoal/white flash on exact whole seconds
    if is_flash {
        ctx.set_fill_style_str("#1f1f1f");
    } else {
        ctx.set_fill_style_str("#080808");
    }
    ctx.fill_rect(0.0, 0.0, w, h);

    // Subtle architectural grid
    ctx.set_stroke_style_str("rgba(255, 255, 255, 0.045)");
    ctx.set_line_width(1.0);
    let mut x = 0.0;
    while x <= w {
        ctx.begin_path();
        ctx.move_to(x, 0.0);
        ctx.line_to(x, h);
        ctx.stroke();
        x += 80.0;
    }
    let mut y = 0.0;
    while y <= h {
        ctx.begin_path();
        ctx.move_to(0.0, y);
        ctx.line_to(w, y);
        ctx.stroke();
        y += 80.0;
    }

    // Crisp outer border flash
    if is_flash {
        ctx.set_stroke_style_str("#ffffff");
        ctx.set_line_width(8.0);
        ctx.stroke_rect(4.0, 4.0, w - 8.0, h - 8.0);
    }

    // Header text
    ctx.set_fill_style_str("#7a7a7a");
    ctx.set_font("600 18px monospace");
    ctx.set_text_align("center");
    let _ = ctx.fill_text(
        "CINESYNC WASM — CALIBRAÇÃO AUDIOVISUAL (60 FPS · BIP 1 KHZ)",
        w * 0.5,
        64.0,
    );

    // Large SMPTE timecode MM:SS.mmm
    let total_ms = media_ms.max(0.0) as u64;
    let mins = (total_ms / 60_000) % 60;
    let secs = (total_ms / 1000) % 60;
    let ms = total_ms % 1000;
    let frame_60 = (ms * 60) / 1000;
    let timecode = format!("{:02}:{:02}.{:03}  F{:02}", mins, secs, ms, frame_60);

    ctx.set_fill_style_str(if is_flash { "#ffffff" } else { "#e5e5e5" });
    ctx.set_font("bold 92px monospace");
    let _ = ctx.fill_text(&timecode, w * 0.5, 225.0);

    // Sweeping sync pendulum track
    let track_x = 140.0;
    let track_w = w - 280.0;
    let track_y = 350.0;
    let track_h = 78.0;

    ctx.set_fill_style_str("#121212");
    ctx.fill_rect(track_x, track_y, track_w, track_h);
    ctx.set_stroke_style_str("rgba(255, 255, 255, 0.12)");
    ctx.set_line_width(1.0);
    ctx.stroke_rect(track_x, track_y, track_w, track_h);

    // Center target gate
    let center_x = w * 0.5;
    ctx.set_fill_style_str(if is_flash {
        "rgba(255, 255, 255, 0.45)"
    } else {
        "rgba(255, 255, 255, 0.14)"
    });
    ctx.fill_rect(center_x - 14.0, track_y - 14.0, 28.0, track_h + 28.0);

    let signed_pos = (std::f64::consts::PI * sec_total).sin();
    let bar_x = center_x + signed_pos * (track_w * 0.45);
    ctx.set_fill_style_str(if is_flash { "#ffffff" } else { "#d4d4d4" });
    ctx.fill_rect(bar_x - 10.0, track_y + 6.0, 20.0, track_h - 12.0);

    // Flash Indicator Pill
    ctx.set_font("bold 28px monospace");
    if is_flash {
        ctx.set_fill_style_str("#ffffff");
        let _ = ctx.fill_text("● BIP — MARCA DE SEGUNDO ●", w * 0.5, 516.0);
    } else if !is_playing {
        ctx.set_fill_style_str("#9a9a9a");
        let _ = ctx.fill_text("PAUSADO — PRESSIONE PLAY", w * 0.5, 516.0);
    } else {
        ctx.set_fill_style_str("#5c5c5c");
        let _ = ctx.fill_text("PRÓXIMO BIP NO CENTRO", w * 0.5, 516.0);
    }

    // Bottom status bar
    ctx.set_fill_style_str("#8a8a8a");
    ctx.set_font("18px monospace");
    let _ = ctx.fill_text(
        &format!(
            "Peers: {}   ·   Relógio: ±{:.1} ms   ·   Compensação: {:+.0} ms",
            peer_count, clock_unc_ms, personal_offset_ms
        ),
        w * 0.5,
        h - 56.0,
    );
}

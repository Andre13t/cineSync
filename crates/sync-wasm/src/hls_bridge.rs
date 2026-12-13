use wasm_bindgen::prelude::*;
use web_sys::{Element, HtmlVideoElement};

#[wasm_bindgen]
extern "C" {
    // Platform & capability detection
    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPlatform"], js_name = isIOS)]
    pub fn is_ios() -> bool;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPlatform"], js_name = isMobile)]
    pub fn is_mobile() -> bool;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPlatform"], js_name = isSmartTV)]
    pub fn is_smart_tv() -> bool;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPlatform"], js_name = isFirefox)]
    pub fn is_firefox() -> bool;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPlatform"], js_name = isLowMemory)]
    pub fn is_low_memory() -> bool;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPlatform"], js_name = canUseHls)]
    pub fn can_use_hls() -> bool;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPlatform"], js_name = setPreservesPitch)]
    pub fn set_preserves_pitch(video: &HtmlVideoElement, enabled: bool);

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPlatform"], js_name = enterFullscreen)]
    pub fn enter_fullscreen(target: &Element, video: &HtmlVideoElement);

    // Unified HLS bridge (hls.js for Chrome/Firefox/Brave/Android + Native HLS for iOS/Safari/Smart TVs)
    #[wasm_bindgen(js_namespace = ["window", "__cinesyncHls"], js_name = load)]
    pub fn hls_load(video: &HtmlVideoElement, url: &str, start_sec: f64) -> bool;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncHls"], js_name = destroy)]
    pub fn hls_destroy();

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncHls"], js_name = isActive)]
    pub fn hls_is_active() -> bool;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncHls"], js_name = nudgeStall)]
    pub fn hls_nudge_stall(target_sec: f64);

    // Real-time WebVTT cue timing shifter
    #[wasm_bindgen(js_namespace = ["window", "__cinesyncSubs"], js_name = applyOffset)]
    pub fn subs_apply_offset(video: &HtmlVideoElement, offset_ms: f64) -> bool;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncSubs"], js_name = watchTrack)]
    pub fn subs_watch_track(track: &Element, video: &HtmlVideoElement, offset_ms: f64);

    // Screen Wake Lock (prevents mobile/TV display sleep during movie playback)
    #[wasm_bindgen(js_namespace = ["window", "__cinesyncWakeLock"], js_name = setActive)]
    pub fn wake_lock_set_active(active: bool);
}

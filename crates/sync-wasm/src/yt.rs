use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = ["window", "__cinesyncYT"], js_name = load)]
    pub fn load(video_id: &str, start_sec: f64);

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncYT"], js_name = unload)]
    pub fn unload();

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncYT"], js_name = play)]
    pub fn play();

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncYT"], js_name = pause)]
    pub fn pause();

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncYT"], js_name = seekTo)]
    pub fn seek_to(sec: f64);

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncYT"], js_name = setRate)]
    pub fn set_rate(rate: f64);

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncYT"], js_name = setVolume)]
    pub fn set_volume(vol_0_to_100: f64);

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncYT"], js_name = isReady)]
    pub fn is_ready() -> bool;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncYT"], js_name = getCurrentTimeMs)]
    pub fn current_time_ms() -> f64;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncYT"], js_name = getDurationMs)]
    pub fn duration_ms() -> f64;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncYT"], js_name = getPlayerState)]
    pub fn player_state() -> i32;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncYT"], js_name = getBufferedAheadMs)]
    pub fn buffered_ahead_ms() -> f64;
}

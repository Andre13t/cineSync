use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPrefetch"], js_name = start)]
    pub fn start(url: &str, total_bytes: f64, mime_type: &str);

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPrefetch"], js_name = reset)]
    pub fn reset();

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPrefetch"], js_name = setEnabled)]
    pub fn set_enabled(enabled: bool);

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPrefetch"], js_name = setYield)]
    pub fn set_yield(should_yield: bool);

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPrefetch"], js_name = setFastMode)]
    pub fn set_fast_mode(fast: bool);

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPrefetch"], js_name = isActive)]
    pub fn is_active() -> bool;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPrefetch"], js_name = isCompleted)]
    pub fn is_completed() -> bool;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPrefetch"], js_name = isSwapped)]
    pub fn is_swapped() -> bool;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPrefetch"], js_name = markSwapped)]
    pub fn mark_swapped();

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPrefetch"], js_name = isSkippedTooLarge)]
    pub fn is_skipped_too_large() -> bool;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPrefetch"], js_name = getDownloadedBytes)]
    pub fn downloaded_bytes() -> f64;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPrefetch"], js_name = getTotalBytes)]
    pub fn total_bytes() -> f64;

    #[wasm_bindgen(js_namespace = ["window", "__cinesyncPrefetch"], js_name = getBlobUrl)]
    pub fn blob_url() -> String;
}

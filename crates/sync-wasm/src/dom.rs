use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    Document, Element, Headers, HtmlCanvasElement, HtmlElement, HtmlInputElement,
    HtmlSelectElement, HtmlVideoElement, Request, RequestInit, RequestMode, Response, Window,
};

pub fn window() -> Window {
    web_sys::window().expect("window should exist")
}

pub fn document() -> Document {
    window().document().expect("document should exist")
}

pub fn perf_now() -> f64 {
    window()
        .performance()
        .map(|p| p.now())
        .unwrap_or(0.0)
}

pub fn el(id: &str) -> Option<Element> {
    document().get_element_by_id(id)
}

pub fn html_el(id: &str) -> Option<HtmlElement> {
    el(id)?.dyn_into::<HtmlElement>().ok()
}

pub fn input_el(id: &str) -> Option<HtmlInputElement> {
    el(id)?.dyn_into::<HtmlInputElement>().ok()
}

pub fn select_el(id: &str) -> Option<HtmlSelectElement> {
    el(id)?.dyn_into::<HtmlSelectElement>().ok()
}

pub fn video_el() -> Option<HtmlVideoElement> {
    el("cinema-video")?.dyn_into::<HtmlVideoElement>().ok()
}

pub fn canvas_el(id: &str) -> Option<HtmlCanvasElement> {
    el(id)?.dyn_into::<HtmlCanvasElement>().ok()
}

pub fn input_val(id: &str) -> String {
    input_el(id).map(|i| i.value()).unwrap_or_default()
}

pub fn set_input_val(id: &str, val: &str) {
    if let Some(i) = input_el(id) {
        i.set_value(val);
    }
}

pub fn set_text(id: &str, text: &str) {
    if let Some(e) = el(id) {
        e.set_text_content(Some(text));
    }
}

pub fn set_html(id: &str, html: &str) {
    if let Some(e) = el(id) {
        e.set_inner_html(html);
    }
}

pub fn set_hidden(id: &str, hidden: bool) {
    if let Some(e) = el(id) {
        let cl = e.class_list();
        if hidden {
            let _ = cl.add_1("hidden");
        } else {
            let _ = cl.remove_1("hidden");
        }
    }
}

pub fn set_class(id: &str, class_name: &str) {
    if let Some(e) = el(id) {
        e.set_class_name(class_name);
    }
}

pub fn set_disabled(id: &str, disabled: bool) {
    if let Some(e) = el(id) {
        if disabled {
            let _ = e.set_attribute("disabled", "true");
        } else {
            let _ = e.remove_attribute("disabled");
        }
    }
}

pub fn show_toast(message: &str, is_error: bool) {
    let Some(container) = el("toast-container") else {
        return;
    };
    let Ok(toast) = document().create_element("div") else {
        return;
    };
    toast.set_class_name(if is_error { "toast error" } else { "toast" });
    toast.set_text_content(Some(message));
    let _ = container.append_child(&toast);

    let toast_clone = toast.clone();
    let cb = Closure::once(Box::new(move || {
        toast_clone.remove();
    }) as Box<dyn FnOnce()>);
    let _ = window().set_timeout_with_callback_and_timeout_and_arguments_0(
        cb.as_ref().unchecked_ref(),
        3400,
    );
    cb.forget();
}

pub fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub fn format_time_ms(ms: f64) -> String {
    if !ms.is_finite() || ms < 0.0 {
        return "00:00".into();
    }
    let total_secs = (ms / 1000.0).floor() as u64;
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if h > 0 {
        format!("{:02}:{:02}:{:02}", h, m, s)
    } else {
        format!("{:02}:{:02}", m, s)
    }
}

/// Human-friendly buffer duration formatter: `14s`, `10m 24s`, `1h 12m`.
pub fn format_buffer_duration_ms(ms: f64) -> String {
    if !ms.is_finite() || ms <= 0.0 {
        return "0s".into();
    }
    let total_secs = (ms / 1000.0).floor() as u64;
    if total_secs < 60 {
        format!("{}s", total_secs)
    } else if total_secs < 3600 {
        let m = total_secs / 60;
        let s = total_secs % 60;
        if s == 0 {
            format!("{}m", m)
        } else {
            format!("{}m {:02}s", m, s)
        }
    } else {
        let h = total_secs / 3600;
        let m = (total_secs % 3600) / 60;
        format!("{}h {:02}m", h, m)
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

pub fn storage_get(key: &str) -> Option<String> {
    window().local_storage().ok()??.get_item(key).ok()?
}

pub fn storage_set(key: &str, val: &str) {
    if let Ok(Some(st)) = window().local_storage() {
        let _ = st.set_item(key, val);
    }
}

pub fn session_get(key: &str) -> Option<String> {
    window().session_storage().ok()??.get_item(key).ok()?
}

pub fn session_set(key: &str, val: &str) {
    if let Ok(Some(st)) = window().session_storage() {
        let _ = st.set_item(key, val);
    }
}

pub async fn fetch_json<T: serde::de::DeserializeOwned>(url: &str) -> Result<T, String> {
    let opts = RequestInit::new();
    opts.set_method("GET");
    opts.set_mode(RequestMode::Cors);
    let req = Request::new_with_str_and_init(url, &opts).map_err(|e| format!("{:?}", e))?;
    let resp_val = JsFuture::from(window().fetch_with_request(&req))
        .await
        .map_err(|e| format!("Erro de rede: {:?}", e))?;
    let resp: Response = resp_val.dyn_into().map_err(|_| "Resposta inválida")?;
    let text = JsFuture::from(resp.text().map_err(|e| format!("{:?}", e))?)
        .await
        .map_err(|e| format!("{:?}", e))?
        .as_string()
        .unwrap_or_default();
    if !resp.ok() {
        return Err(if text.is_empty() {
            format!("HTTP {}", resp.status())
        } else {
            text
        });
    }
    serde_json::from_str(&text).map_err(|e| format!("JSON inválido: {}", e))
}

pub async fn post_json<B: serde::Serialize, T: serde::de::DeserializeOwned>(
    url: &str,
    body: &B,
) -> Result<T, String> {
    let json = serde_json::to_string(body).map_err(|e| e.to_string())?;
    let opts = RequestInit::new();
    opts.set_method("POST");
    opts.set_mode(RequestMode::Cors);
    opts.set_body(&JsValue::from_str(&json));
    let headers = Headers::new().map_err(|e| format!("{:?}", e))?;
    let _ = headers.set("Content-Type", "application/json");
    opts.set_headers(&headers);

    let req = Request::new_with_str_and_init(url, &opts).map_err(|e| format!("{:?}", e))?;
    let resp_val = JsFuture::from(window().fetch_with_request(&req))
        .await
        .map_err(|e| format!("Erro de rede: {:?}", e))?;
    let resp: Response = resp_val.dyn_into().map_err(|_| "Resposta inválida")?;
    let text = JsFuture::from(resp.text().map_err(|e| format!("{:?}", e))?)
        .await
        .map_err(|e| format!("{:?}", e))?
        .as_string()
        .unwrap_or_default();
    if !resp.ok() {
        return Err(if text.is_empty() {
            format!("HTTP {}", resp.status())
        } else {
            text
        });
    }
    serde_json::from_str(&text).map_err(|e| format!("JSON inválido: {}", e))
}

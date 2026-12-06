use js_sys::Reflect;
use sync_core::AcousticClapDetector;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{
    AnalyserNode, AudioContext, MediaStream, MediaStreamAudioSourceNode, MediaStreamConstraints,
    OscillatorType,
};

/// WebAudio precision synthesizer + WASM acoustic clap/reaction detector.
pub struct AudioLab {
    ctx: Option<AudioContext>,
    mic_active: bool,
    mic_stream: Option<MediaStream>,
    _mic_source: Option<MediaStreamAudioSourceNode>,
    analyser: Option<AnalyserNode>,
    pcm_buf: Vec<f32>,
    clap_detector: AcousticClapDetector,
    pub last_level: f32,
}

impl Default for AudioLab {
    fn default() -> Self {
        Self {
            ctx: None,
            mic_active: false,
            mic_stream: None,
            _mic_source: None,
            analyser: None,
            pcm_buf: vec![0.0_f32; 1024],
            clap_detector: AcousticClapDetector::default(),
            last_level: 0.0,
        }
    }
}

impl AudioLab {
    /// Lazily create and resume the browser AudioContext (must be called after user interaction).
    pub fn ensure_context(&mut self) -> Option<&AudioContext> {
        if self.ctx.is_none() {
            if let Ok(ctx) = AudioContext::new() {
                self.ctx = Some(ctx);
            }
        }
        if let Some(ref ctx) = self.ctx {
            let _ = ctx.resume();
        }
        self.ctx.as_ref()
    }

    /// Estimate browser audio output latency (`baseLatency + outputLatency`) in ms.
    pub fn measured_output_latency_ms(&mut self) -> f64 {
        let Some(ctx) = self.ensure_context() else {
            return 0.0;
        };
        let base = Reflect::get(ctx, &JsValue::from_str("baseLatency"))
            .ok()
            .and_then(|v| v.as_f64())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.0);
        let out = Reflect::get(ctx, &JsValue::from_str("outputLatency"))
            .ok()
            .and_then(|v| v.as_f64())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.0);
        (base + out) * 1000.0
    }

    /// Play a crisp sample-accurate tone (e.g. 1000Hz sync beep or 880Hz reaction chime)
    /// `delay_ms` into the future using WebAudio hardware clock scheduling.
    pub fn schedule_beep(&mut self, freq_hz: f32, duration_ms: f64, gain_level: f32, delay_ms: f64) {
        let Some(ctx) = self.ensure_context() else {
            return;
        };
        let Ok(osc) = ctx.create_oscillator() else {
            return;
        };
        let Ok(gain) = ctx.create_gain() else {
            return;
        };

        osc.set_type(OscillatorType::Sine);
        let start = ctx.current_time() + (delay_ms.max(0.0) / 1000.0);
        let dur = (duration_ms.max(15.0)) / 1000.0;

        let _ = osc.frequency().set_value_at_time(freq_hz, start);
        let _ = gain.gain().set_value_at_time(0.0001, start);
        let _ = gain
            .gain()
            .exponential_ramp_to_value_at_time(gain_level.clamp(0.01, 0.5), start + 0.004);
        let _ = gain
            .gain()
            .exponential_ramp_to_value_at_time(0.0001, start + dur);

        let _ = osc.connect_with_audio_node(&gain);
        let _ = gain.connect_with_audio_node(&ctx.destination());
        let _ = osc.start_with_when(start);
        let _ = osc.stop_with_when(start + dur + 0.01);
    }

    /// Enable raw microphone analysis for WASM acoustic clap / spoken "JÁ!" detection.
    pub async fn enable_microphone(&mut self) -> Result<(), String> {
        let window = web_sys::window().ok_or("Window indisponível")?;
        let devices = window
            .navigator()
            .media_devices()
            .map_err(|_| "Microfone indisponível (requer localhost ou HTTPS)".to_string())?;

        let audio_opts = js_sys::Object::new();
        let _ = Reflect::set(&audio_opts, &"echoCancellation".into(), &JsValue::FALSE);
        let _ = Reflect::set(&audio_opts, &"noiseSuppression".into(), &JsValue::FALSE);
        let _ = Reflect::set(&audio_opts, &"autoGainControl".into(), &JsValue::FALSE);

        let constraints = MediaStreamConstraints::new();
        constraints.set_audio(&audio_opts.into());
        constraints.set_video(&JsValue::FALSE);

        let promise = devices
            .get_user_media_with_constraints(&constraints)
            .map_err(|_| "Permissão de microfone negada.".to_string())?;

        let val = wasm_bindgen_futures::JsFuture::from(promise)
            .await
            .map_err(|_| "Não foi possível acessar o microfone.".to_string())?;
        let stream: MediaStream = val
            .dyn_into()
            .map_err(|_| "MediaStream inválido.".to_string())?;

        let ctx = self
            .ensure_context()
            .ok_or("Falha ao iniciar AudioContext".to_string())?;
        let source = ctx
            .create_media_stream_source(&stream)
            .map_err(|_| "Falha ao conectar microfone ao AudioContext".to_string())?;
        let analyser = ctx
            .create_analyser()
            .map_err(|_| "Falha ao criar AnalyserNode".to_string())?;
        analyser.set_fft_size(1024);
        let _ = source.connect_with_audio_node(&analyser);

        self.mic_stream = Some(stream);
        self._mic_source = Some(source);
        self.analyser = Some(analyser);
        self.mic_active = true;
        Ok(())
    }

    pub fn disable_microphone(&mut self) {
        if let Some(ref stream) = self.mic_stream {
            let tracks = stream.get_tracks();
            for i in 0..tracks.length() {
                if let Ok(t) = tracks.get(i).dyn_into::<web_sys::MediaStreamTrack>() {
                    t.stop();
                }
            }
        }
        self.mic_stream = None;
        self._mic_source = None;
        self.analyser = None;
        self.mic_active = false;
        self.last_level = 0.0;
    }

    pub fn is_mic_active(&self) -> bool {
        self.mic_active
    }

    /// Sample current microphone PCM buffer and run the pure-Rust WASM clap detector.
    /// Returns `Some(peak)` when a sharp clap/shout occurs!
    pub fn poll_microphone(&mut self, now_ms: f64) -> Option<f32> {
        let analyser = self.analyser.as_ref()?;
        analyser.get_float_time_domain_data(&mut self.pcm_buf);

        let mut peak = 0.0_f32;
        for &s in &self.pcm_buf {
            peak = peak.max(s.abs());
        }
        self.last_level = peak;
        self.clap_detector.process_pcm_frame(&self.pcm_buf, now_ms)
    }
}

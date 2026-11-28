//! Line-numbered, syntax-highlighted PostgreSQL SQL editor & highlighted code
//! viewer powered by Highlight.js (`pgsql` + `json`) loaded from jsDelivr CDN.

use dioxus::prelude::*;

#[cfg(target_arch = "wasm32")]
mod js {
    use wasm_bindgen::JsCast;
    use wasm_bindgen::prelude::*;
    use wasm_bindgen_futures::JsFuture;

    #[wasm_bindgen(inline_js = r#"
const HLJS_CORE = "https://cdn.jsdelivr.net/gh/highlightjs/cdn-release@11.11.1/build/es/core.min.js";
const HLJS_PGSQL = "https://cdn.jsdelivr.net/gh/highlightjs/cdn-release@11.11.1/build/es/languages/pgsql.min.js";
const HLJS_JSON = "https://cdn.jsdelivr.net/gh/highlightjs/cdn-release@11.11.1/build/es/languages/json.min.js";

let hljsInstance = null;
let loadPromise = null;

export function jsLoadHljs() {
    if (hljsInstance) return Promise.resolve(true);
    if (!loadPromise) {
        loadPromise = Promise.all([
            import(/* @vite-ignore */ HLJS_CORE),
            import(/* @vite-ignore */ HLJS_PGSQL),
            import(/* @vite-ignore */ HLJS_JSON),
        ]).then(([core, pgsql, json]) => {
            const h = core.default;
            h.registerLanguage("pgsql", pgsql.default);
            h.registerLanguage("json", json.default);
            hljsInstance = h;
            return true;
        });
    }
    return loadPromise;
}

function escapeHtml(s) {
    return s
        .replace(/&/g, "&amp;")
        .replace(/</g, "&lt;")
        .replace(/>/g, "&gt;");
}

export function jsHighlight(lang, code) {
    if (!hljsInstance) return escapeHtml(code);
    try {
        return hljsInstance.highlight(code, { language: lang, ignoreIllegals: true }).value;
    } catch (_) {
        return escapeHtml(code);
    }
}

export async function jsCopyText(text) {
    if (navigator?.clipboard?.writeText) {
        await navigator.clipboard.writeText(text);
        return true;
    }
    return false;
}

export function jsDetectInitialLightTheme() {
    try {
        const saved = localStorage.getItem("locksmith-theme");
        if (saved === "light") return true;
        if (saved === "dark") return false;
        return !!window.matchMedia?.("(prefers-color-scheme: light)")?.matches;
    } catch (_) {
        return false;
    }
}

export function jsApplyTheme(isLight) {
    const mode = isLight ? "light" : "dark";
    try {
        document.documentElement.dataset.theme = mode;
        localStorage.setItem("locksmith-theme", mode);
        let link = document.getElementById("hljs-theme");
        if (!link) {
            link = document.createElement("link");
            link.id = "hljs-theme";
            link.rel = "stylesheet";
            document.head.appendChild(link);
        }
        link.href = isLight
            ? "https://cdn.jsdelivr.net/gh/highlightjs/cdn-release@11.11.1/build/styles/github.min.css"
            : "https://cdn.jsdelivr.net/gh/highlightjs/cdn-release@11.11.1/build/styles/github-dark-dimmed.min.css";
    } catch (_) {}
}
"#)]
    extern "C" {
        fn jsLoadHljs() -> js_sys::Promise;
        fn jsHighlight(lang: &str, code: &str) -> String;
        fn jsCopyText(text: &str) -> js_sys::Promise;
        fn jsDetectInitialLightTheme() -> bool;
        fn jsApplyTheme(is_light: bool);
    }

    pub async fn ensure_hljs_loaded() -> bool {
        JsFuture::from(jsLoadHljs()).await.is_ok()
    }

    pub fn highlight_html(lang: &str, code: &str) -> String {
        jsHighlight(lang, code)
    }

    pub async fn copy_to_clipboard(text: &str) -> bool {
        JsFuture::from(jsCopyText(text)).await.is_ok()
    }

    pub fn detect_initial_light_theme() -> bool {
        jsDetectInitialLightTheme()
    }

    pub fn apply_theme(is_light: bool) {
        jsApplyTheme(is_light);
    }

    pub fn sync_editor_scroll(ta_id: &str, pre_id: &str, gutter_id: &str) {
        let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
            return;
        };
        let Some(ta) = doc
            .get_element_by_id(ta_id)
            .and_then(|e| e.dyn_into::<web_sys::HtmlTextAreaElement>().ok())
        else {
            return;
        };
        let top = ta.scroll_top();
        let left = ta.scroll_left();
        if let Some(pre) = doc.get_element_by_id(pre_id) {
            pre.set_scroll_top(top);
            pre.set_scroll_left(left);
        }
        if let Some(gutter) = doc.get_element_by_id(gutter_id) {
            gutter.set_scroll_top(top);
        }
    }

    pub fn insert_indent_at_caret(ta_id: &str, current: &str) -> Option<String> {
        let doc = web_sys::window()?.document()?;
        let ta = doc
            .get_element_by_id(ta_id)?
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .ok()?;
        let start = ta.selection_start().ok().flatten()? as usize;
        let end = ta.selection_end().ok().flatten()? as usize;
        let mut byte_start = current.len();
        let mut byte_end = current.len();
        let mut utf16 = 0usize;
        for (byte_idx, ch) in current.char_indices() {
            if utf16 == start {
                byte_start = byte_idx;
            }
            if utf16 == end {
                byte_end = byte_idx;
                break;
            }
            utf16 += ch.len_utf16();
        }
        let mut updated = String::with_capacity(current.len() + 2);
        updated.push_str(&current[..byte_start]);
        updated.push_str("  ");
        updated.push_str(&current[byte_end..]);
        let new_pos = (start + 2) as u32;
        let ta_clone = ta.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let _ = ta_clone.set_selection_range(new_pos, new_pos);
        });
        Some(updated)
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod js {
    pub async fn ensure_hljs_loaded() -> bool {
        false
    }
    pub fn highlight_html(_lang: &str, code: &str) -> String {
        code.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }
    pub async fn copy_to_clipboard(_text: &str) -> bool {
        false
    }
    pub fn detect_initial_light_theme() -> bool {
        false
    }
    pub fn apply_theme(_is_light: bool) {}
    pub fn sync_editor_scroll(_ta_id: &str, _pre_id: &str, _gutter_id: &str) {}
    pub fn insert_indent_at_caret(_ta_id: &str, _current: &str) -> Option<String> {
        None
    }
}

pub use js::{apply_theme, copy_to_clipboard, detect_initial_light_theme, ensure_hljs_loaded};

#[component]
pub fn SqlEditor(
    id: &'static str,
    value: String,
    placeholder: &'static str,
    /// Reactive flag ticked once Highlight.js finishes loading from CDN.
    hljs_ready: bool,
    #[props(default = 270)] height_px: u32,
    on_change: EventHandler<String>,
    on_submit: EventHandler<()>,
) -> Element {
    let _ = hljs_ready;
    let ta_id = format!("{id}-ta");
    let pre_id = format!("{id}-pre");
    let gutter_id = format!("{id}-gutter");

    let mut highlighted = js::highlight_html("pgsql", &value);
    if value.ends_with('\n') {
        highlighted.push(' ');
    }
    let line_count = value.split('\n').count().max(1);

    let ta_scroll = ta_id.clone();
    let pre_scroll = pre_id.clone();
    let gutter_scroll = gutter_id.clone();

    let ta_tab = ta_id.clone();
    let val_for_tab = value.clone();

    rsx! {
        div {
            class: "code-editor",
            style: "min-height: {height_px}px;",

            div {
                class: "code-gutter",
                id: "{gutter_id}",
                aria_hidden: "true",
                for n in 1..=line_count {
                    div { class: "code-line-num", "{n}" }
                }
            }

            div { class: "code-surface",
                pre {
                    class: "code-highlight hljs",
                    id: "{pre_id}",
                    aria_hidden: "true",
                    code {
                        class: "language-pgsql",
                        dangerous_inner_html: "{highlighted}",
                    }
                }

                textarea {
                    class: "code-textarea",
                    id: "{ta_id}",
                    value: "{value}",
                    placeholder: "{placeholder}",
                    spellcheck: "false",
                    autocomplete: "off",
                    oninput: move |evt| {
                        on_change.call(evt.value());
                        js::sync_editor_scroll(&ta_id, &pre_id, &gutter_id);
                    },
                    onscroll: move |_| {
                        js::sync_editor_scroll(&ta_scroll, &pre_scroll, &gutter_scroll);
                    },
                    onkeydown: move |evt| {
                        let mods = evt.modifiers();
                        if evt.key() == Key::Enter && (mods.meta() || mods.ctrl()) {
                            evt.prevent_default();
                            on_submit.call(());
                        } else if evt.key() == Key::Tab {
                            evt.prevent_default();
                            if let Some(updated) = js::insert_indent_at_caret(&ta_tab, &val_for_tab) {
                                on_change.call(updated);
                            }
                        }
                    },
                }
            }
        }
    }
}

#[component]
pub fn HighlightedCode(lang: &'static str, code: String, hljs_ready: bool) -> Element {
    let _ = hljs_ready;
    let html = js::highlight_html(lang, &code);
    rsx! {
        pre { class: "code-output hljs",
            code {
                class: "language-{lang}",
                dangerous_inner_html: "{html}",
            }
        }
    }
}

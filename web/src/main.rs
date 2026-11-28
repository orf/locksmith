mod nix;
mod pg_connector;
mod sql_editor;
mod unkernel;

use dioxus::prelude::*;
use locksmith::{DBObject, InspectedStatement, Lock, TableLock};
use nix::{
    DEFAULT_POSTGRES_ID, LazyStoreStats, POSTGRES_VERSIONS, PostgresVersion, clear_all_caches,
};
use pg_connector::{BootStage, PostgresVm};
use sql_editor::{
    HighlightedCode, SqlEditor, apply_theme, copy_to_clipboard, detect_initial_light_theme,
    ensure_hljs_loaded,
};

const MAIN_CSS: Asset = asset!("/assets/main.css");

const DEFAULT_SCHEMA: &str = r#"CREATE TABLE customers (
    id   serial PRIMARY KEY,
    name text NOT NULL
);

CREATE TABLE orders (
    id          serial PRIMARY KEY,
    customer_id integer NOT NULL REFERENCES customers (id),
    price       numeric NOT NULL
);

CREATE INDEX orders_price_idx ON orders (price);"#;

const DEFAULT_STATEMENT: &str = "ALTER TABLE orders DROP COLUMN customer_id;";

struct Preset {
    name: &'static str,
    tag: &'static str,
    sql: &'static str,
}

const PRESETS: &[Preset] = &[
    Preset {
        name: "Drop FK column",
        tag: "locks both tables",
        sql: "ALTER TABLE orders DROP COLUMN customer_id;",
    },
    Preset {
        name: "Add FK column",
        tag: "blocks parent writes",
        sql: "ALTER TABLE orders ADD COLUMN billing_customer_id integer REFERENCES customers (id);",
    },
    Preset {
        name: "Alter PK type",
        tag: "table rewrite",
        sql: "ALTER TABLE customers ALTER COLUMN id TYPE bigint;",
    },
    Preset {
        name: "Create index",
        tag: "blocks writes",
        sql: "CREATE INDEX customers_name_idx ON customers (name);",
    },
    Preset {
        name: "Add nullable column",
        tag: "metadata only",
        sql: "ALTER TABLE customers ADD COLUMN email text;",
    },
];

#[derive(Clone, PartialEq)]
enum VmStatus {
    Idle,
    Booting {
        detail: String,
        progress_pct: Option<f64>,
    },
    Ready {
        version_id: &'static str,
        label: &'static str,
        banner: String,
        prebuilt_pgdata: bool,
    },
    Error(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResultTab {
    Overview,
    Json,
    Markdown,
}

fn lock_severity_class(lock: &Lock) -> &'static str {
    match lock {
        Lock::AccessExclusiveLock => "badge badge-danger",
        Lock::ExclusiveLock | Lock::ShareRowExclusiveLock | Lock::ShareLock => "badge badge-warn",
        Lock::ShareUpdateExclusiveLock | Lock::RowExclusiveLock => "badge badge-info",
        Lock::RowShareLock | Lock::AccessShareLock | Lock::Unknown(_) => "badge badge-ok",
    }
}

fn lock_description(lock: &Lock) -> &'static str {
    match lock {
        Lock::AccessExclusiveLock => "Blocks all reads & writes (SELECT, INSERT, UPDATE, DELETE)",
        Lock::ExclusiveLock => "Blocks writes & SELECT FOR UPDATE; allows plain SELECT",
        Lock::ShareRowExclusiveLock => "Blocks writes & concurrent CREATE INDEX; allows SELECT",
        Lock::ShareLock => "Blocks writes (INSERT, UPDATE, DELETE); allows SELECT",
        Lock::ShareUpdateExclusiveLock => {
            "Blocks VACUUM, ANALYZE, ALTER TABLE & CREATE INDEX CONCURRENTLY"
        }
        Lock::RowExclusiveLock => "Normal write lock (INSERT/UPDATE/DELETE); blocks DDL",
        Lock::RowShareLock => "Row-level lock (SELECT FOR UPDATE / FOR SHARE)",
        Lock::AccessShareLock => "Read-only (SELECT); conflicts only with AccessExclusiveLock",
        Lock::Unknown(_) => "Unknown PostgreSQL lock mode",
    }
}

fn format_markdown_report(statement: &str, result: &InspectedStatement) -> String {
    let mut locks: Vec<TableLock> = result.locks.iter().cloned().collect();
    locks.sort();
    let mut rewrites: Vec<DBObject> = result.rewrites.iter().cloned().collect();
    rewrites.sort();
    let mut added: Vec<DBObject> = result.added_objects.iter().cloned().collect();
    added.sort();
    let mut removed: Vec<DBObject> = result.removed_objects.iter().cloned().collect();
    removed.sort();

    let mut md = format!(
        "### Locksmith Statement Inspection\n\n```sql\n{}\n```\n\n",
        statement.trim()
    );
    md.push_str("#### Locks\n");
    if locks.is_empty() {
        md.push_str("- None\n");
    } else {
        for tl in &locks {
            md.push_str(&format!("- `{}`: `{}`\n", tl.table.name, tl.lock));
        }
    }
    md.push_str("\n#### Table Rewrites\n");
    if rewrites.is_empty() {
        md.push_str("- None\n");
    } else {
        for obj in &rewrites {
            md.push_str(&format!("- `{obj}`\n"));
        }
    }
    if !added.is_empty() || !removed.is_empty() {
        md.push_str("\n#### Schema Changes\n");
        for obj in &added {
            md.push_str(&format!("- `+` {obj}\n"));
        }
        for obj in &removed {
            md.push_str(&format!("- `-` {obj}\n"));
        }
    }
    md
}

fn main() {
    dioxus::launch(App);
}

#[component]
fn App() -> Element {
    let mut selected_pg = use_signal(|| DEFAULT_POSTGRES_ID.to_owned());
    let mut schema_sql = use_signal(|| DEFAULT_SCHEMA.to_owned());
    let mut statement_sql = use_signal(|| DEFAULT_STATEMENT.to_owned());
    let mut hljs_ready = use_signal(|| false);
    let mut is_light = use_signal(detect_initial_light_theme);

    let mut vm_handle = use_signal(|| None::<PostgresVm>);
    let mut vm_status = use_signal(|| VmStatus::Idle);
    let mut lazy_stats = use_signal(|| None::<LazyStoreStats>);
    let inspecting = use_signal(|| false);
    let inspect_error = use_signal(|| None::<String>);
    let last_result = use_signal(|| None::<(String, InspectedStatement, f64)>);
    let mut logs = use_signal(Vec::<String>::new);
    let mut logs_open = use_signal(|| false);
    let mut support_warning = use_signal(|| None::<String>);

    // Load Highlight.js, apply initial theme, and check browser JSPI support on mount.
    use_effect(move || {
        apply_theme(*is_light.read());
        spawn(async move {
            if ensure_hljs_loaded().await {
                hljs_ready.set(true);
            }
        });
        spawn(async move {
            match unkernel::check_support().await {
                Ok(report) if !report.ok => {
                    support_warning.set(Some(format!(
                        "This browser cannot run unkernel: {}",
                        report.problems.join("; ")
                    )));
                }
                Err(e) => {
                    support_warning.set(Some(format!("Could not load unkernel SDK: {e}")));
                }
                _ => {}
            }
        });
    });

    let find_selected = move || -> PostgresVersion {
        let id = selected_pg.read().clone();
        POSTGRES_VERSIONS
            .iter()
            .copied()
            .find(|v| v.id == id)
            .unwrap_or(POSTGRES_VERSIONS[0])
    };

    let trigger_inspect = move || {
        let mut vm_handle = vm_handle;
        let mut vm_status = vm_status;
        let mut lazy_stats = lazy_stats;
        let mut inspecting = inspecting;
        let mut inspect_error = inspect_error;
        let mut last_result = last_result;
        let mut logs = logs;

        if *inspecting.read() || matches!(*vm_status.read(), VmStatus::Booting { .. }) {
            return;
        }
        let target_ver = find_selected();
        let schema = schema_sql.read().clone();
        let stmt = statement_sql.read().clone();

        inspect_error.set(None);
        inspecting.set(true);

        spawn(async move {
            let needs_boot = match vm_handle.read().as_ref() {
                Some(vm) => vm.version.id != target_ver.id,
                None => true,
            };

            let active_vm = if needs_boot {
                if let Some(old) = vm_handle.write().take() {
                    old.stop();
                }
                lazy_stats.set(None);
                vm_status.set(VmStatus::Booting {
                    detail: format!("Preparing {}…", target_ver.label),
                    progress_pct: Some(8.0),
                });

                let boot_res = PostgresVm::boot(
                    target_ver,
                    |stage| match stage {
                        BootStage::WalkingClosure { discovered } => {
                            vm_status.set(VmStatus::Booting {
                                detail: format!(
                                    "Walking Nix closure metadata ({discovered} store paths)…"
                                ),
                                progress_pct: Some(22.0),
                            });
                        }
                        BootStage::BootingKernel => {
                            vm_status.set(VmStatus::Booting {
                                detail: "Booting Linux 7.x in WebAssembly…".into(),
                                progress_pct: Some(42.0),
                            });
                        }
                        BootStage::RestoringPgData => {
                            vm_status.set(VmStatus::Booting {
                                detail: "Restoring prebuilt PostgreSQL cluster…".into(),
                                progress_pct: Some(70.0),
                            });
                        }
                        BootStage::InitDb => {
                            vm_status.set(VmStatus::Booting {
                                detail: "Initializing PostgreSQL cluster (initdb)…".into(),
                                progress_pct: Some(60.0),
                            });
                        }
                        BootStage::StartingPostgres => {
                            vm_status.set(VmStatus::Booting {
                                detail: "Starting PostgreSQL server…".into(),
                                progress_pct: Some(88.0),
                            });
                        }
                        BootStage::Ready {
                            version_banner,
                            prebuilt_pgdata,
                        } => {
                            vm_status.set(VmStatus::Ready {
                                version_id: target_ver.id,
                                label: target_ver.label,
                                banner: version_banner,
                                prebuilt_pgdata,
                            });
                        }
                    },
                    move |stats| {
                        let mut s = lazy_stats;
                        s.set(Some(stats));
                    },
                    |line| {
                        logs.write().push(line);
                    },
                )
                .await;

                match boot_res {
                    Ok(vm) => {
                        vm_handle.set(Some(vm.clone()));
                        vm
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        logs.write().push(format!("ERROR: {msg}"));
                        vm_status.set(VmStatus::Error(msg.clone()));
                        inspect_error.set(Some(msg));
                        inspecting.set(false);
                        return;
                    }
                }
            } else {
                vm_handle.read().clone().unwrap()
            };

            logs.write().push(format!(
                "Inspecting statement on {}…",
                active_vm.version.label
            ));
            match active_vm.inspect(&schema, &stmt).await {
                Ok((res, elapsed_ms)) => {
                    logs.write().push(format!(
                        "Inspection finished in {:.0} ms (locks={}, rewrites={}, added={}, removed={})",
                        elapsed_ms,
                        res.locks.len(),
                        res.rewrites.len(),
                        res.added_objects.len(),
                        res.removed_objects.len()
                    ));
                    last_result.set(Some((stmt, res, elapsed_ms)));
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    logs.write().push(format!("Inspection error: {msg}"));
                    inspect_error.set(Some(msg));
                }
            }
            inspecting.set(false);
        });
    };

    let on_clear_cache = move |_| {
        if *inspecting.read() || matches!(*vm_status.read(), VmStatus::Booting { .. }) {
            return;
        }
        spawn(async move {
            if let Some(old) = vm_handle.write().take() {
                old.stop();
            }
            vm_status.set(VmStatus::Idle);
            lazy_stats.set(None);
            let _ = clear_all_caches().await;
            logs.write()
                .push("Cleared Browser Cache API (Nix NARs and pgdata caches).".into());
        });
    };

    let status_snapshot = vm_status.read().clone();
    let is_busy = *inspecting.read() || matches!(status_snapshot, VmStatus::Booting { .. });
    let result_snapshot = last_result.read().clone();
    let lazy_snapshot = lazy_stats.read().clone();
    let log_count = logs.read().len();
    let log_text = logs.read().join("\n");
    let active_ver = find_selected();
    let cur_stmt = statement_sql.read().clone();
    let is_hljs_ready = *hljs_ready.read();
    let light_mode = *is_light.read();
    let theme_attr = if light_mode { "light" } else { "dark" };

    rsx! {
        document::Link { rel: "stylesheet", href: MAIN_CSS }

        div { class: "theme-root", "data-theme": "{theme_attr}",
            div { class: "page-bg" }
            div { class: "app",
            header { class: "topbar",
                div { class: "brand",
                    div { class: "brand-mark",
                        svg {
                            width: "18",
                            height: "18",
                            view_box: "0 0 24 24",
                            fill: "none",
                            stroke: "currentColor",
                            stroke_width: "2.1",
                            stroke_linecap: "round",
                            stroke_linejoin: "round",
                            rect { x: "3", y: "11", width: "18", height: "11", rx: "2", ry: "2" }
                            path { d: "M7 11V7a5 5 0 0 1 10 0v4" }
                        }
                    }
                    h1 { "Locksmith" }
                    span { class: "brand-sep", "/" }
                    span { class: "brand-sub", "PostgreSQL Lock Inspector" }
                }

                div { class: "controls",
                    select {
                        class: "select",
                        aria_label: "PostgreSQL version",
                        value: "{selected_pg}",
                        disabled: is_busy,
                        onchange: move |evt| selected_pg.set(evt.value()),
                        for pg in POSTGRES_VERSIONS {
                            option { value: "{pg.id}", "{pg.label}" }
                        }
                    }

                    button {
                        class: "btn btn-primary",
                        disabled: is_busy,
                        onclick: move |_| trigger_inspect(),
                        if is_busy {
                            span { class: "spinner" }
                            "Running…"
                        } else {
                            svg {
                                width: "14",
                                height: "14",
                                view_box: "0 0 24 24",
                                fill: "currentColor",
                                polygon { points: "6 4 20 12 6 20 6 4" }
                            }
                            "Inspect locks"
                            kbd { class: "kbd", "⌘↵" }
                        }
                    }

                    button {
                        class: "btn btn-ghost",
                        title: "Clear cached Nix store paths and pgdata snapshots",
                        disabled: is_busy,
                        onclick: on_clear_cache,
                        "Clear cache"
                    }

                    button {
                        class: "btn btn-icon",
                        title: if light_mode { "Switch to dark mode" } else { "Switch to light mode" },
                        aria_label: if light_mode { "Switch to dark mode" } else { "Switch to light mode" },
                        onclick: move |_| {
                            let next = !*is_light.read();
                            is_light.set(next);
                            apply_theme(next);
                        },
                        if light_mode {
                            // Moon icon
                            svg {
                                width: "16",
                                height: "16",
                                view_box: "0 0 24 24",
                                fill: "none",
                                stroke: "currentColor",
                                stroke_width: "2",
                                stroke_linecap: "round",
                                stroke_linejoin: "round",
                                path { d: "M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z" }
                            }
                        } else {
                            // Sun icon
                            svg {
                                width: "16",
                                height: "16",
                                view_box: "0 0 24 24",
                                fill: "none",
                                stroke: "currentColor",
                                stroke_width: "2",
                                stroke_linecap: "round",
                                stroke_linejoin: "round",
                                circle { cx: "12", cy: "12", r: "4" }
                                path { d: "M12 2v2" }
                                path { d: "M12 20v2" }
                                path { d: "m4.93 4.93 1.41 1.41" }
                                path { d: "m17.66 17.66 1.41 1.41" }
                                path { d: "M2 12h2" }
                                path { d: "M20 12h2" }
                                path { d: "m6.34 17.66-1.41 1.41" }
                                path { d: "m19.07 4.93-1.41 1.41" }
                            }
                        }
                    }
                }
            }

            if let Some(warn) = support_warning.read().as_ref() {
                div { class: "banner-error", "{warn}" }
            }

            // Compact runtime strip
            div { class: "runtime-strip",
                div { class: "runtime-row",
                    div { class: "runtime-left",
                        match &status_snapshot {
                            VmStatus::Idle => rsx! {
                                span { class: "status-dot dot-idle" }
                                span { class: "runtime-text",
                                    "Ready to boot "
                                    strong { "{active_ver.label}" }
                                    " in WebAssembly"
                                }
                            },
                            VmStatus::Booting { detail, .. } => rsx! {
                                span { class: "status-dot dot-busy" }
                                span { class: "runtime-text", "{detail}" }
                            },
                            VmStatus::Ready { label, banner, prebuilt_pgdata, .. } => rsx! {
                                span { class: "status-dot dot-ready" }
                                span {
                                    class: "runtime-text",
                                    title: "{banner}",
                                    if *inspecting.read() {
                                        "Inspecting statement on {label}…"
                                    } else {
                                        "{label} running in WASM"
                                    }
                                }
                                if *prebuilt_pgdata {
                                    span { class: "pill pill-ok", "prebuilt pgdata" }
                                }
                            },
                            VmStatus::Error(err) => rsx! {
                                span { class: "status-dot dot-error" }
                                span { class: "runtime-text runtime-err", "Boot failed: {err}" }
                            },
                        }
                    }

                    div { class: "runtime-right",
                        if let Some(st) = &lazy_snapshot {
                            span {
                                class: "telemetry",
                                title: "Last loaded Nix store path: {st.last_path}",
                                "{st.loaded_paths}/{st.total_paths} Nix paths ({st.loaded_compressed_bytes as f64 / 1e6:.1} MB)"
                            }
                        }
                        if let Some((_, _, ms)) = &result_snapshot {
                            span { class: "telemetry-sep", "·" }
                            span { class: "telemetry", "{ms:.0} ms" }
                        }
                        button {
                            class: "log-toggle",
                            onclick: move |_| {
                                let cur = *logs_open.read();
                                logs_open.set(!cur);
                            },
                            if *logs_open.read() {
                                "Hide logs ({log_count})"
                            } else {
                                "Logs ({log_count})"
                            }
                        }
                    }
                }

                if let VmStatus::Booting { progress_pct: Some(pct), .. } = &status_snapshot {
                    div { class: "progress-track",
                        div { class: "progress-fill", style: "width: {pct:.1}%;" }
                    }
                }

                if *logs_open.read() {
                    pre { class: "logs-drawer",
                        if log_text.is_empty() {
                            "No VM logs yet."
                        } else {
                            "{log_text}"
                        }
                    }
                }
            }

            if let Some(err) = inspect_error.read().as_ref() {
                div { class: "banner-error", "{err}" }
            }

            // Dual syntax-highlighted SQL editors
            div { class: "editors-grid",
                section { class: "editor-panel",
                    div { class: "panel-header",
                        div { class: "panel-title-group",
                            span { class: "panel-title", "Schema" }
                            span { class: "panel-hint", "Fresh database per run" }
                        }
                        button {
                            class: "link-btn",
                            disabled: is_busy,
                            onclick: move |_| schema_sql.set(DEFAULT_SCHEMA.to_owned()),
                            "Reset"
                        }
                    }
                    SqlEditor {
                        id: "schema",
                        value: schema_sql.read().clone(),
                        placeholder: "CREATE TABLE ...",
                        hljs_ready: is_hljs_ready,
                        height_px: 290,
                        on_change: move |val| schema_sql.set(val),
                        on_submit: move |_| trigger_inspect(),
                    }
                }

                section { class: "editor-panel",
                    div { class: "panel-header",
                        div { class: "panel-title-group",
                            span { class: "panel-title", "Migration Statement" }
                            span { class: "panel-hint", "Press ⌘↵ to inspect" }
                        }
                    }
                    div { class: "preset-bar",
                        for preset in PRESETS {
                            button {
                                class: if cur_stmt.trim() == preset.sql { "preset-chip preset-active" } else { "preset-chip" },
                                disabled: is_busy,
                                onclick: move |_| statement_sql.set(preset.sql.to_owned()),
                                span { class: "preset-name", "{preset.name}" }
                                span { class: "preset-tag", "{preset.tag}" }
                            }
                        }
                    }
                    SqlEditor {
                        id: "statement",
                        value: cur_stmt,
                        placeholder: "ALTER TABLE ...",
                        hljs_ready: is_hljs_ready,
                        height_px: 230,
                        on_change: move |val| statement_sql.set(val),
                        on_submit: move |_| trigger_inspect(),
                    }
                }
            }

            if let Some((stmt, res, _)) = result_snapshot {
                ResultsView {
                    statement: stmt,
                    result: res,
                    hljs_ready: is_hljs_ready,
                }
            }

            footer { class: "footer",
                "Runs 100% client-side via "
                a { href: "https://github.com/pithings/unkernel", target: "_blank", rel: "noreferrer", "unkernel" }
                " ({unkernel::UNKERNEL_VERSION}) · PostgreSQL builds from "
                code { "cache.nixos.org" }
                " · Locksmith compiled to WebAssembly"
            }
            }
        }
    }
}

#[component]
fn ResultsView(statement: String, result: InspectedStatement, hljs_ready: bool) -> Element {
    let mut active_tab = use_signal(|| ResultTab::Overview);
    let mut copied = use_signal(|| false);

    let mut locks: Vec<TableLock> = result.locks.iter().cloned().collect();
    locks.sort();
    let mut rewrites: Vec<DBObject> = result.rewrites.iter().cloned().collect();
    rewrites.sort();
    let mut added: Vec<DBObject> = result.added_objects.iter().cloned().collect();
    added.sort();
    let mut removed: Vec<DBObject> = result.removed_objects.iter().cloned().collect();
    removed.sort();

    let pretty_json = serde_json::to_string_pretty(&result).unwrap_or_default();
    let markdown = format_markdown_report(&statement, &result);

    let has_rewrite = !rewrites.is_empty();
    let access_excl_count = locks
        .iter()
        .filter(|l| matches!(l.lock, Lock::AccessExclusiveLock))
        .count();
    let has_write_blocking = locks.iter().any(|l| {
        matches!(
            l.lock,
            Lock::AccessExclusiveLock
                | Lock::ExclusiveLock
                | Lock::ShareRowExclusiveLock
                | Lock::ShareLock
        )
    });

    let (impact_class, impact_title, impact_detail) = if has_rewrite {
        (
            "impact impact-high",
            "High risk — Table rewrite with AccessExclusiveLock",
            format!(
                "Rewrites {} while locking {} table{} exclusively. All concurrent reads and writes will queue until the rewrite completes.",
                rewrites
                    .iter()
                    .map(|r| r.to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                locks.len(),
                if locks.len() == 1 { "" } else { "s" }
            ),
        )
    } else if access_excl_count > 1 {
        let locked_names = locks
            .iter()
            .filter(|l| matches!(l.lock, Lock::AccessExclusiveLock))
            .map(|l| l.table.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        (
            "impact impact-high",
            "Multi-table AccessExclusiveLock (no table rewrite)",
            format!(
                "Locks multiple tables ({locked_names}) with AccessExclusiveLock — blocks all reads and writes on every listed table while acquiring and committing, even though no table is rewritten."
            ),
        )
    } else if has_write_blocking {
        (
            "impact impact-warn",
            "Blocks concurrent writes (no table rewrite)",
            format!(
                "Acquires write-blocking lock(s) across {} table{} with no full table rewrite. Watch lock_timeout if tables have long-running transactions.",
                locks.len(),
                if locks.len() == 1 { "" } else { "s" }
            ),
        )
    } else {
        (
            "impact impact-ok",
            "Low risk — No blocking locks or table rewrites",
            "Does not acquire exclusive locks or rewrite existing table storage.".to_owned(),
        )
    };

    let tab = *active_tab.read();
    let json_for_copy = pretty_json.clone();
    let md_for_copy = markdown.clone();

    rsx! {
        section { class: "results-section",
            div { class: "{impact_class}",
                div { class: "impact-title", "{impact_title}" }
                div { class: "impact-detail", "{impact_detail}" }
            }

            div { class: "results-bar",
                div { class: "tabs",
                    button {
                        class: if tab == ResultTab::Overview { "tab tab-active" } else { "tab" },
                        onclick: move |_| {
                            active_tab.set(ResultTab::Overview);
                            copied.set(false);
                        },
                        "Overview"
                    }
                    button {
                        class: if tab == ResultTab::Json { "tab tab-active" } else { "tab" },
                        onclick: move |_| {
                            active_tab.set(ResultTab::Json);
                            copied.set(false);
                        },
                        "JSON"
                    }
                    button {
                        class: if tab == ResultTab::Markdown { "tab tab-active" } else { "tab" },
                        onclick: move |_| {
                            active_tab.set(ResultTab::Markdown);
                            copied.set(false);
                        },
                        "Markdown"
                    }
                }

                if tab != ResultTab::Overview {
                    button {
                        class: "btn btn-sm",
                        onclick: move |_| {
                            let text = if tab == ResultTab::Json {
                                json_for_copy.clone()
                            } else {
                                md_for_copy.clone()
                            };
                            spawn(async move {
                                if copy_to_clipboard(&text).await {
                                    copied.set(true);
                                }
                            });
                        },
                        if *copied.read() { "Copied" } else { "Copy" }
                    }
                }
            }

            match tab {
                ResultTab::Overview => rsx! {
                    div { class: "overview-grid",
                        div { class: "card",
                            div { class: "card-head",
                                h3 { "Table Locks" }
                                span { class: "count-pill", "{locks.len()}" }
                            }
                            if locks.is_empty() {
                                p { class: "empty-state", "No table locks acquired." }
                            } else {
                                ul { class: "lock-list",
                                    for tl in locks {
                                        li { class: "lock-row",
                                            div { class: "lock-row-top",
                                                span { class: "table-name", "{tl.table.name}" }
                                                span { class: "{lock_severity_class(&tl.lock)}", "{tl.lock}" }
                                            }
                                            div { class: "lock-desc", "{lock_description(&tl.lock)}" }
                                        }
                                    }
                                }
                            }
                        }

                        div { class: "side-cards",
                            div { class: "card",
                                div { class: "card-head",
                                    h3 { "Table Rewrites" }
                                    span { class: "count-pill", "{rewrites.len()}" }
                                }
                                if rewrites.is_empty() {
                                    p { class: "empty-state empty-ok", "No table rewrites detected." }
                                } else {
                                    ul { class: "item-list",
                                        for obj in rewrites {
                                            li { class: "item-row item-danger",
                                                span { "{obj}" }
                                                span { class: "badge badge-danger", "REWRITE" }
                                            }
                                        }
                                    }
                                }
                            }

                            div { class: "card",
                                div { class: "card-head",
                                    h3 { "Schema Changes" }
                                    span { class: "count-pill", "{added.len() + removed.len()}" }
                                }
                                if added.is_empty() && removed.is_empty() {
                                    p { class: "empty-state", "No catalog objects added or removed." }
                                } else {
                                    ul { class: "diff-list",
                                        for obj in removed {
                                            li { class: "diff-row diff-rem",
                                                span { class: "diff-sign", "−" }
                                                span { "{obj}" }
                                            }
                                        }
                                        for obj in added {
                                            li { class: "diff-row diff-add",
                                                span { class: "diff-sign", "+" }
                                                span { "{obj}" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                },
                ResultTab::Json => rsx! {
                    div { class: "output-card",
                        HighlightedCode { lang: "json", code: pretty_json, hljs_ready }
                    }
                },
                ResultTab::Markdown => rsx! {
                    div { class: "output-card",
                        pre { class: "code-output", "{markdown}" }
                    }
                },
            }
        }
    }
}

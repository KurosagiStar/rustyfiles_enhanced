//! Settings > Eklentiler: the add-ons rustyfiles can install (`addons.rs`), each with its version, licence and source, and Install,
//! Update and Remove. The list is read when the page is first shown (and with "Yeniden dene" after a failure); an install runs on a
//! thread of its own and says how far it is.
//!
//! UPDATES (the user, 2026-12-08: "addons'larda otomatik güncelleme, güncelleme denetleme"). The list is also read in the background,
//! half a minute after the start and then every six hours ([`start_checks`]). A newer version of an installed add-on is shown in the
//! status bar, where one click updates it; with "Eklentileri kendiliğinden güncelle" (off by default) it is installed by itself, once
//! HyperDownload is not downloading anything. An update stops the running add-on first and starts it again after ([`install_blocking`]),
//! so the new version is the one that runs.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::*;

use crate::addons::{self, AddonInfo, Manifest};
use crate::settings_view::{button, card, section};
use crate::t;
use crate::theme::Palette;

/// An install or update under way: the bytes so far and in all, and its cancel switch.
struct Busy {
    done: Arc<AtomicU64>,
    total: u64,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    manifest: Option<Result<Manifest, String>>,
    loading: bool,
    busy: HashMap<String, Busy>,
    /// The last thing that went wrong with an add-on (shown under it until the next try).
    errors: HashMap<String, String>,
}

impl Global for State {}

fn state(cx: &mut App) -> &mut State {
    if !cx.has_global::<State>() {
        cx.set_global(State::default());
    }
    cx.global_mut::<State>()
}

fn load(cx: &mut App) {
    let st = state(cx);
    if st.loading {
        return;
    }
    st.loading = true;
    cx.spawn(async move |cx| {
        let got = cx.background_spawn(async { addons::fetch_manifest() }).await;
        cx.update(|cx| {
            let st = cx.global_mut::<State>();
            st.loading = false;
            st.manifest = Some(got);
            cx.refresh_windows();
        });
    })
    .detach();
}

/// What the add-on is for, in the user's language (the list's own words are English).
fn description(id: &str) -> Option<&'static str> {
    match id {
        "hyperdownload" => Some(t!("İndirme yöneticisi: bir dosyayı birçok bağlantıyla birden indirir, duraklatılıp kaldığı yerden sürdürülür; torrent ve magnet bağlantılarını da indirir")),
        "hypertask" => Some(t!("Görev yöneticisi: çalışan işlemler, hizmetler ve işlemci, bellek, disk, ağ ve ekran kartı kullanımı")),
        _ => None,
    }
}

/// Installs or updates `info` with the add-on stopped for it. HyperDownload, when it runs, is asked to end (it saves its list of
/// downloads and takes them up again when it starts), the new version goes in beside the old one, and it is started again when it was
/// running. Before this an update left the old version running until the next start of the PC or of the add-on. Blocking.
pub(crate) fn install_blocking(info: &AddonInfo, progress: &dyn Fn(u64, u64), cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    let hd = info.id == crate::hyperdownload::ID;
    let was_running = hd
        && addons::installed(&info.id).is_some()
        && crate::hyperdownload::running().is_some_and(|rpc| {
            let _ = rpc.call("aria2.shutdown", vec![]);
            true
        });
    if was_running {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while std::time::Instant::now() < until && crate::hyperdownload::running().is_some() {
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }
    let r = addons::install(info, progress, cancelled).map(|_| ());
    // HyperDownload: the browsers learn where its host is
    if r.is_ok() && hd {
        crate::hyperdownload::register_host();
    }
    // (after a failed update too: the old version is still the installed one)
    if was_running {
        let _ = crate::hyperdownload::connect();
    }
    r
}

/// Whether a list of downloads (HyperDownload's `aria2.tellActive`) has one still downloading. A torrent that is complete and only
/// seeds does not count. Pure.
fn downloading(active: &[serde_json::Value]) -> bool {
    let num = |v: &serde_json::Value| v.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| v.as_u64()).unwrap_or(0);
    active.iter().any(|d| {
        let total = num(&d["totalLength"]);
        total == 0 || num(&d["completedLength"]) < total
    })
}

/// Whether HyperDownload is downloading something now. Blocking.
fn hd_busy() -> bool {
    crate::hyperdownload::running()
        .and_then(|rpc| rpc.call("aria2.tellActive", vec![]).ok())
        .and_then(|v| v.as_array().cloned())
        .is_some_and(|list| downloading(&list))
}

/// The installed add-ons the list has a newer version of, for this processor.
fn updates_in(m: &Manifest) -> Vec<AddonInfo> {
    m.addons
        .iter()
        .filter(|i| i.file().is_some() && addons::installed(&i.id).is_some_and(|h| addons::newer(&i.version, &h.version)))
        .cloned()
        .collect()
}

/// The updates the last background check found, until they are installed (the status bar offers them).
static WAITING: std::sync::Mutex<Vec<AddonInfo>> = std::sync::Mutex::new(Vec::new());

/// The first add-on update waiting, as "HyperDownload 0.3.0", for the status bar.
pub fn update_waiting() -> Option<String> {
    WAITING.lock().ok()?.first().map(|i| format!("{} {}", i.name, i.version))
}

/// Starts the background checks for add-on updates. (A test copy with its own `RUSTYFILES_CONFIG_DIR` has its own add-ons there,
/// so it checks and updates only those; `RUSTYFILES_ADDONS_MANIFEST` gives it a list of its own.)
pub fn start_checks(cx: &mut App) {
    cx.spawn(async move |cx| {
        cx.background_executor().timer(std::time::Duration::from_secs(30)).await;
        loop {
            if addons::installed(crate::hyperdownload::ID).is_some() {
                if let Ok(m) = cx.background_spawn(async { addons::fetch_manifest() }).await {
                    let ups = updates_in(&m);
                    let auto = cx.update(|cx| {
                        // the page shows what was read now (and its Update button)
                        state(cx).manifest = Some(Ok(m));
                        cx.global::<crate::settings::Settings>().addons_auto_update
                    });
                    *WAITING.lock().unwrap() = ups.clone();
                    let _ = cx.update(|cx| cx.refresh_windows());
                    if auto {
                        for info in ups {
                            // only while nothing is downloading; otherwise at the next check
                            if !cx.background_spawn(async { hd_busy() }).await {
                                let _ = cx.update(|cx| update_now(info, cx));
                            }
                        }
                    }
                }
            }
            cx.background_executor().timer(std::time::Duration::from_secs(6 * 60 * 60)).await;
        }
    })
    .detach();
}

/// The status bar's click: every waiting update is installed.
pub fn update_waiting_now(cx: &mut App) {
    let list = WAITING.lock().map(|w| w.clone()).unwrap_or_default();
    for info in list {
        update_now(info, cx);
    }
}

/// Updates one add-on with a card in the Status Center that shows the download.
fn update_now(info: AddonInfo, cx: &mut App) {
    if state(cx).busy.contains_key(&info.id) {
        return;
    }
    let title = format!("{} {} {}", t!("Eklenti güncelleniyor:"), info.name, info.version);
    let id = info.id.clone();
    let on_done: crate::status_center::OnDone = Box::new(move |ok, cx: &mut App| {
        if ok {
            if let Ok(mut w) = WAITING.lock() {
                w.retain(|i| i.id != id);
            }
        }
        cx.refresh_windows();
    });
    crate::status_center::start_with_id(
        cx,
        title,
        move |t| {
            let progress = |done: u64, total: u64| (t.on_progress)((total / 1024) as u32, (done / 1024) as u32, None);
            install_blocking(&info, &progress, &|| t.cancel.load(Ordering::Relaxed)).map(|_| true).map_err(|e| anyhow::anyhow!(e))
        },
        Some(on_done),
    );
}

fn install(info: AddonInfo, cx: &mut App) {
    let id = info.id.clone();
    let done = Arc::new(AtomicU64::new(0));
    let cancel = Arc::new(AtomicBool::new(false));
    let total = info.file().map_or(0, |f| f.size);
    let st = state(cx);
    st.errors.remove(&id);
    st.busy.insert(id.clone(), Busy { done: done.clone(), total, cancel: cancel.clone() });
    // the page shows the progress: it is drawn again now and then while the install runs
    cx.spawn({
        let id = id.clone();
        async move |cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(250)).await;
                let going = cx.update(|cx| {
                    cx.refresh_windows();
                    cx.try_global::<State>().is_some_and(|s| s.busy.contains_key(&id))
                });
                if !going {
                    break;
                }
            }
        }
    })
    .detach();
    cx.spawn(async move |cx| {
        let (d, c) = (done.clone(), cancel.clone());
        let installed_id = info.id.clone();
        let got = cx
            .background_spawn(async move { install_blocking(&info, &|n, _| d.store(n, Ordering::Relaxed), &|| c.load(Ordering::Relaxed)) })
            .await;
        cx.update(|cx| {
            if got.is_ok() {
                if let Ok(mut w) = WAITING.lock() {
                    w.retain(|i| i.id != installed_id);
                }
            }
            let st = cx.global_mut::<State>();
            st.busy.remove(&id);
            if let Err(e) = got {
                st.errors.insert(id, e);
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

/// Removes an add-on: its running program is ended first, off the interface thread.
///
/// WHY (discussions 825 and 827: "clicking the Remove button did nothing ... I had to manually open Task Manager, locate the process,
/// and end the task before I could remove it"). HyperDownload keeps running in the background after a download, and a browser keeps
/// its host started from the same folder while the extension is on; Windows does not delete a program that is running, so the folder
/// stayed and the button only showed an error under the card. The add-on is asked to end (HyperDownload's own shutdown call, which
/// saves its list), and whatever still runs from its folder a moment later is ended.
fn remove(id: String, cx: &mut App) {
    let task = cx.background_spawn({
        let id = id.clone();
        async move {
            if id == crate::hyperdownload::ID {
                crate::hyperdownload::unregister_host();
                if let Some(rpc) = crate::hyperdownload::running() {
                    let _ = rpc.call("aria2.shutdown", vec![]);
                }
            }
            if let Some(dir) = addons::dir_of(&id) {
                let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
                while std::time::Instant::now() < until && !rf_win::folder_procs::running_in(&dir).is_empty() {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                rf_win::folder_procs::end_in(&dir, std::time::Duration::from_secs(3));
            }
            addons::remove(&id)
        }
    });
    cx.spawn(async move |cx| {
        let got = task.await;
        let _ = cx.update(|cx| {
            let st = state(cx);
            match got {
                Ok(()) => {
                    st.errors.remove(&id);
                }
                Err(e) => {
                    st.errors.insert(id, format!("{}: {e}", t!("Kaldırılamadı (program açık olabilir)")));
                }
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

fn open_url(url: String) {
    std::thread::spawn(move || {
        let _ = rf_win::shell::open(std::path::Path::new(&url));
    });
}

/// HyperDownload's folder for what the browsers hand it (HyperDownload issues 1 and 3). The browser's helper reads it from
/// `host.json`, written again at each change, so it holds from the next download on.
fn download_folder_card(p: &Palette, cx: &mut App) -> AnyElement {
    let s = cx.global::<crate::settings::Settings>();
    let custom = !s.hd_downloads.trim().is_empty();
    let shown = crate::hyperdownload::download_folder(s).map(|d| d.display().to_string()).unwrap_or_default();
    card(
        p,
        L::FolderDown,
        t!("İndirme klasörü"),
        Some(shown.as_str()),
        h_flex()
            .gap_2()
            .children(custom.then(|| {
                button("hd-downloads-reset", p, t!("Varsayılan"), |_, cx| {
                    crate::settings::update(cx, |s| s.hd_downloads.clear());
                    // (off this thread: the registration waits a moment for the add-on's own)
                    let now = cx.global::<crate::settings::Settings>().clone();
                    cx.background_spawn(async move { crate::hyperdownload::register_host_with(&now) }).detach();
                })
            }))
            .child(button("hd-downloads", p, t!("Değiştir…"), |_, cx| {
                let (tx, rx) = futures::channel::oneshot::channel::<Option<std::path::PathBuf>>();
                let title = t!("İndirmelerin klasörünü seçin");
                rf_win::sta::run(move |owner| {
                    let _ = tx.send(rf_win::dialogs::pick(owner, title, rf_win::dialogs::Pick::Folder));
                });
                cx.spawn(async move |cx| {
                    if let Ok(Some(path)) = rx.await {
                        let _ = cx.update(|cx| {
                            crate::settings::update(cx, |s| s.hd_downloads = path.to_string_lossy().into_owned());
                            let now = cx.global::<crate::settings::Settings>().clone();
                            cx.background_spawn(async move { crate::hyperdownload::register_host_with(&now) }).detach();
                        });
                    }
                })
                .detach();
            }))
            .into_any_element(),
    )
}

/// The key of an add-on's browser extension in the page's state (what is busy, what went wrong).
fn extension_key(id: &str) -> String {
    format!("{id}-extension")
}

/// HyperDownload's browser extension, which is not in the browsers' stores yet and so is loaded by hand. What can be done for
/// the user is done here: the extension's folder is put ready (downloaded, checked against the list's SHA-256, in a place that
/// stays), its path is copied, and the browser is opened. The rest is theirs there (the extensions page, Developer mode, "Load
/// unpacked", paste): a browser lets no program add an extension for it, and Chrome does not even open `chrome://extensions`
/// when it is named on its command line (tried 2026-12-05: a new tab came up instead), so the card says the address to type.
///
/// WHY (Discord, 2026-12-04: "i can't load the unpacked extension", after choosing the repository's folder instead of the one
/// inside it; the user: "there is no way to install the extension in HyperDownload's settings").
fn extension_card(info: &AddonInfo, p: &Palette, cx: &mut App) -> Option<AnyElement> {
    info.extension.as_ref()?;
    let key = extension_key(&info.id);
    let busy = state(cx).busy.contains_key(&key);
    let error = state(cx).errors.get(&key).cloned();
    let mut desc = t!("Tarayıcının indirmelerini HyperDownload'a verir. Henüz mağazalarda değil, elle yüklenir: tarayıcınızın düğmesine basın (klasör hazırlanır, yolu panoya kopyalanır, tarayıcı açılır). Tarayıcıda adres çubuğuna chrome://extensions yazın (Edge: edge://extensions, Brave: brave://extensions), Geliştirici modunu açın, \"Paketlenmemiş öğe yükle\"ye basın ve klasör kutusuna yolu yapıştırın.").to_string();
    if let (Some(v), Some(dir)) = (addons::extension_version(&info.id), addons::extension_dir(&info.id)) {
        desc.push('\n');
        desc.push_str(&format!("{} {v} · {}", t!("Hazır olan sürüm:"), dir.display()));
    }
    if let Some(e) = &error {
        desc.push('\n');
        desc.push_str(e);
    }
    let browsers = crate::hyperdownload::browsers();
    if browsers.is_empty() {
        desc.push('\n');
        desc.push_str(t!("Chrome, Edge, Brave, Yandex Browser, Vivaldi ya da Opera bulunamadı."));
    }
    let control: AnyElement = if busy {
        div().text_sm().text_color(p.text_secondary).child(t!("Hazırlanıyor…")).into_any_element()
    } else {
        let mut row = h_flex().gap_2();
        for b in browsers {
            let (info, exe) = (info.clone(), b.exe);
            row = row.child(button(SharedString::from(format!("hd-extension-{}", b.name)), p, b.name, move |_, cx| load_extension(info.clone(), exe.clone(), cx)));
        }
        row.into_any_element()
    };
    Some(card(p, L::Puzzle, t!("Tarayıcı uzantısı"), Some(&desc), control))
}

/// A browser's button of [`extension_card`]: the folder ready (as it is when it already is this version's), its path on the
/// clipboard, the browser open.
fn load_extension(info: AddonInfo, exe: std::path::PathBuf, cx: &mut App) {
    let key = extension_key(&info.id);
    let st = state(cx);
    st.errors.remove(&key);
    st.busy.insert(key.clone(), Busy { done: Arc::new(AtomicU64::new(0)), total: 0, cancel: Arc::new(AtomicBool::new(false)) });
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let got = cx
            .background_spawn(async move {
                match (addons::extension_version(&info.id), addons::extension_dir(&info.id)) {
                    (Some(v), Some(dir)) if v == info.version => Ok(dir),
                    _ => addons::install_extension(&info, &|| false),
                }
            })
            .await;
        cx.update(|cx| {
            let failed = match got {
                Ok(dir) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(dir.to_string_lossy().into_owned()));
                    std::process::Command::new(&exe).spawn().err().map(|e| format!("{}: {e}", exe.display()))
                }
                Err(e) => Some(e),
            };
            let st = cx.global_mut::<State>();
            st.busy.remove(&key);
            if let Some(e) = failed {
                st.errors.insert(key, e);
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

pub fn page(p: &Palette, cx: &mut App) -> Vec<AnyElement> {
    if state(cx).manifest.is_none() {
        load(cx);
    }
    let mut out: Vec<AnyElement> = vec![
        div()
            .text_sm()
            .text_color(p.text_secondary)
            .child(t!("Eklentiler rustyfiles'a ayrı programlar olarak eklenir: yalnızca siz kurunca indirilir, rustyfiles'ın listesindeki parmak iziyle (SHA-256) denetlenir ve istediğiniz zaman kaldırılır."))
            .into_any_element(),
    ];
    let st = state(cx);
    let manifest = match &st.manifest {
        None => {
            out.push(div().pt_3().text_sm().text_color(p.text_secondary).child(t!("Eklenti listesi okunuyor…")).into_any_element());
            return out;
        }
        Some(Err(e)) => {
            let e = e.clone();
            out.push(card(p, L::CircleAlert, t!("Eklenti listesi okunamadı"), Some(&e), button("addons-retry", p, t!("Yeniden dene"), |_, cx| {
                state(cx).manifest = None;
                load(cx);
            })));
            return out;
        }
        Some(Ok(m)) => m.clone(),
    };
    let auto = cx.global::<crate::settings::Settings>().addons_auto_update;
    out.push(card(
        p,
        L::RefreshCw,
        t!("Eklentileri kendiliğinden güncelle"),
        Some(t!("Yeni sürüm çıkınca kendiliğinden kurulur; HyperDownload bir şey indiriyorsa indirme bitene kadar bekler. Kapalıyken yeni sürüm durum çubuğunda haber verilir.")),
        crate::settings_view::switch("addons-auto-update", p, auto, move |_, cx| crate::settings::update(cx, |s| s.addons_auto_update = !auto)),
    ));
    out.push(section(p, t!("Kullanılabilir")));
    if manifest.addons.is_empty() {
        out.push(div().text_sm().text_color(p.text_secondary).child(t!("Şu an kurulabilecek bir eklenti yok.")).into_any_element());
    }
    for info in manifest.addons {
        let id = info.id.clone();
        let have = addons::installed(&id);
        let busy = state(cx).busy.get(&id).map(|b| (b.done.load(Ordering::Relaxed), b.total, b.cancel.clone()));
        let error = state(cx).errors.get(&id).cloned();
        let available = info.file().is_some();
        let mut facts = Vec::new();
        match &have {
            Some(h) => facts.push(format!("{} {}", t!("Kurulu:"), h.version)),
            None => facts.push(format!("{} {}", t!("Sürüm:"), info.version)),
        }
        if let Some(h) = &have
            && addons::newer(&info.version, &h.version)
        {
            facts.push(format!("{} {}", t!("Yeni sürüm:"), info.version));
        }
        facts.push(info.license.clone());
        if let Some(f) = info.file().filter(|f| f.size > 0) {
            facts.push(format!("{:.1} MB", f.size as f64 / 1e6));
        }
        let mut desc = description(&id).map(str::to_string).unwrap_or_default();
        if !desc.is_empty() {
            desc.push('\n');
        }
        desc.push_str(&facts.join(" · "));
        if let Some(e) = &error {
            desc.push('\n');
            desc.push_str(e);
        }
        if !available {
            desc.push('\n');
            desc.push_str(t!("Bu işlemci için henüz bir sürümü yok."));
        }
        let control: AnyElement = match (busy, &have) {
            (Some((done, total, cancel)), _) => {
                let text = if total > 0 { format!("{} {}%", t!("İndiriliyor"), (done * 100 / total.max(1)).min(100)) } else { format!("{} {:.1} MB", t!("İndiriliyor"), done as f64 / 1e6) };
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_sm().text_color(p.text_secondary).child(text))
                    .child(button(SharedString::from(format!("addon-cancel-{id}")), p, t!("İptal"), move |_, _| cancel.store(true, Ordering::Relaxed)))
                    .into_any_element()
            }
            (None, Some(h)) => {
                let mut row = h_flex().gap_2();
                // a program of its own (HyperTask): opened from here. It had no other way in (Discord, 2026-12-10: "I don't even know how
                // to start it"). HyperDownload is not: it runs in the background and its window is the app's Downloads page.
                if id != crate::hyperdownload::ID
                    && let Some(exe) = addons::program(&id)
                {
                    row = row.child(button(SharedString::from(format!("addon-open-{id}")), p, t!("Aç"), move |_, cx| {
                        // (the add-on takes rustyfiles' theme and language for its first frame: HyperTask's README)
                        let s = cx.global::<crate::settings::Settings>();
                        let theme = match s.theme {
                            crate::settings::ThemePref::System => "system",
                            crate::settings::ThemePref::Light => "light",
                            crate::settings::ThemePref::Dark => "dark",
                            crate::settings::ThemePref::Black => "black",
                        };
                        let args = ["--theme".to_string(), theme.to_string(), "--lang".to_string(), s.language.code().to_string()];
                        let exe = exe.clone();
                        std::thread::spawn(move || {
                            if let Err(e) = std::process::Command::new(&exe).args(&args).spawn() {
                                log::warn!("add-on: could not start {}: {e}", exe.display());
                            }
                        });
                    }));
                }
                if available && addons::newer(&info.version, &h.version) {
                    let i = info.clone();
                    row = row.child(button(SharedString::from(format!("addon-update-{id}")), p, t!("Güncelle"), move |_, cx| install(i.clone(), cx)));
                }
                let rid = id.clone();
                row.child(button(SharedString::from(format!("addon-remove-{id}")), p, t!("Kaldır"), move |_, cx| remove(rid.clone(), cx))).into_any_element()
            }
            (None, None) if available => {
                let i = info.clone();
                button(SharedString::from(format!("addon-install-{id}")), p, t!("Kur"), move |_, cx| install(i.clone(), cx))
            }
            (None, None) => div().into_any_element(),
        };
        out.push(card(p, L::Download, &info.name, Some(&desc), control));
        if id == crate::hyperdownload::ID && have.is_some() {
            out.push(download_folder_card(p, cx));
            let own = cx.global::<crate::settings::Settings>().hd_own_window;
            out.push(card(
                p,
                L::PictureInPicture2,
                t!("İndirilenler ayrı pencerede açılsın"),
                Some(t!("Kenar çubuğundaki HyperDownload satırı, sayfayı sekme yerine kendi penceresinde açar")),
                crate::settings_view::switch("hd-own-window", p, own, move |_, cx| crate::settings::update(cx, |s| s.hd_own_window = !own)),
            ));
            out.extend(extension_card(&info, p, cx));
        }
        let source = info.source.clone();
        if !source.is_empty() {
            out.push(
                div()
                    .id(SharedString::from(format!("addon-source-{id}")))
                    .pl_4()
                    .pt_1()
                    .text_xs()
                    .text_color(p.accent)
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .child(format!("{} {}", t!("Kaynak kodu:"), source))
                    .on_click(move |_, _, _| open_url(source.clone()))
                    .into_any_element(),
            );
        }
    }
    let _ = v_flex;
    out
}

#[cfg(test)]
mod tests {
    use super::downloading;
    use serde_json::json;

    /// An automatic update waits while something downloads, not while a finished torrent seeds.
    #[test]
    fn only_unfinished_downloads_hold_an_update() {
        assert!(!downloading(&[]));
        assert!(!downloading(&[json!({"totalLength": "100", "completedLength": "100"})]));
        assert!(downloading(&[json!({"totalLength": "100", "completedLength": "40"})]));
        // a magnet still looking for its metadata has no size yet
        assert!(downloading(&[json!({"totalLength": "0", "completedLength": "0"})]));
        assert!(downloading(&[json!({"totalLength": 100, "completedLength": 99})]));
    }
}

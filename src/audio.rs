use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::mpsc;
use std::thread;

use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, S_OK};
use windows::Win32::Media::Audio::{
    AudioSessionStateActive, AudioSessionStateExpired, IAudioSessionControl2,
    IAudioSessionEnumerator, IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume,
    MMDeviceEnumerator, eMultimedia, eRender,
};
use windows::Win32::Storage::Packaging::Appx::GetPackageFamilyName;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::{Interface, PWSTR};

pub const SYSTEM_SOUNDS_KEY: &str = "__SYSTEM_SOUNDS__";

/// Perceptual audio-taper exponent (~2.2 gives ~-13 dB at 50% and smooth low-volume steps).
const VOLUME_CURVE_EXP: f32 = 2.2;

/// Converts perceptual volume (0.0..=1.0) to linear WASAPI amplitude (0.0..=1.0).
pub fn perceptual_to_linear(perceptual: f32) -> f32 {
    let p = perceptual.clamp(0.0, 1.0);
    if p <= 0.0 {
        0.0
    } else if p >= 1.0 {
        1.0
    } else {
        p.powf(VOLUME_CURVE_EXP)
    }
}

/// Converts linear WASAPI amplitude (0.0..=1.0) to perceptual volume (0.0..=1.0).
pub fn linear_to_perceptual(linear: f32) -> f32 {
    let l = linear.clamp(0.0, 1.0);
    if l <= 0.0 {
        0.0
    } else if l >= 1.0 {
        1.0
    } else {
        l.powf(1.0 / VOLUME_CURVE_EXP)
    }
}

#[derive(Debug, Clone)]
pub struct AudioAppSession {
    pub exe_name: String,
    pub display_name: String,
    pub volume: f32,
    pub muted: bool,
    pub active: bool,
    pub session_count: usize,
    pub package_family: Option<String>,
}

#[derive(Debug, Clone)]
pub struct VolumeChangeResult {
    pub exe_path: Option<String>,
    pub display_name: String,
    pub new_volume: f32,
    pub muted: bool,
}

enum AudioCommand {
    ListSessions {
        reply: mpsc::Sender<Result<Vec<AudioAppSession>, String>>,
    },
    AdjustVolume {
        exe_name: String,
        delta: f32,
        reply: mpsc::Sender<Result<Option<VolumeChangeResult>, String>>,
    },
    ToggleMute {
        exe_name: String,
        reply: mpsc::Sender<Result<Option<VolumeChangeResult>, String>>,
    },
    SetVolume {
        exe_name: String,
        volume: f32,
        reply: mpsc::Sender<Result<bool, String>>,
    },
    SetMute {
        exe_name: String,
        muted: bool,
        reply: mpsc::Sender<Result<bool, String>>,
    },
    Shutdown,
}

#[derive(Clone)]
pub struct AudioController {
    tx: mpsc::Sender<AudioCommand>,
}

impl AudioController {
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::channel::<AudioCommand>();
        thread::Builder::new()
            .name("wasapi-audio-worker".into())
            .spawn(move || audio_worker_loop(rx))
            .expect("Failed to spawn WASAPI audio worker thread");
        Self { tx }
    }

    pub fn list_sessions(&self) -> Result<Vec<AudioAppSession>, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(AudioCommand::ListSessions { reply: reply_tx })
            .map_err(|_| "Audio worker kanalına ulaşılamadı".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "Audio worker yanıt vermedi".to_string())?
    }

    pub fn adjust_volume(
        &self,
        exe_name: &str,
        delta: f32,
    ) -> Result<Option<VolumeChangeResult>, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(AudioCommand::AdjustVolume {
                exe_name: exe_name.to_string(),
                delta,
                reply: reply_tx,
            })
            .map_err(|_| "Audio worker kanalına ulaşılamadı".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "Audio worker yanıt vermedi".to_string())?
    }

    pub fn toggle_mute(&self, exe_name: &str) -> Result<Option<VolumeChangeResult>, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(AudioCommand::ToggleMute {
                exe_name: exe_name.to_string(),
                reply: reply_tx,
            })
            .map_err(|_| "Audio worker kanalına ulaşılamadı".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "Audio worker yanıt vermedi".to_string())?
    }

    pub fn set_volume(&self, exe_name: &str, volume: f32) -> Result<bool, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(AudioCommand::SetVolume {
                exe_name: exe_name.to_string(),
                volume: volume.clamp(0.0, 1.0),
                reply: reply_tx,
            })
            .map_err(|_| "Audio worker kanalına ulaşılamadı".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "Audio worker yanıt vermedi".to_string())?
    }

    pub fn set_mute(&self, exe_name: &str, muted: bool) -> Result<bool, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(AudioCommand::SetMute {
                exe_name: exe_name.to_string(),
                muted,
                reply: reply_tx,
            })
            .map_err(|_| "Audio worker kanalına ulaşılamadı".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "Audio worker yanıt vermedi".to_string())?
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(AudioCommand::Shutdown);
    }
}

fn audio_worker_loop(rx: mpsc::Receiver<AudioCommand>) {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };

    while let Ok(cmd) = rx.recv() {
        match cmd {
            AudioCommand::ListSessions { reply } => {
                let res = unsafe { list_audio_sessions_com() };
                let _ = reply.send(res);
            }
            AudioCommand::AdjustVolume {
                exe_name,
                delta,
                reply,
            } => {
                let res = unsafe { adjust_app_volume_com(&exe_name, delta) };
                let _ = reply.send(res);
            }
            AudioCommand::ToggleMute { exe_name, reply } => {
                let res = unsafe { toggle_app_mute_com(&exe_name) };
                let _ = reply.send(res);
            }
            AudioCommand::SetVolume {
                exe_name,
                volume,
                reply,
            } => {
                let res = unsafe { set_app_volume_com(&exe_name, volume) };
                let _ = reply.send(res);
            }
            AudioCommand::SetMute {
                exe_name,
                muted,
                reply,
            } => {
                let res = unsafe { set_app_mute_com(&exe_name, muted) };
                let _ = reply.send(res);
            }
            AudioCommand::Shutdown => break,
        }
    }

    if com_ok {
        unsafe {
            CoUninitialize();
        }
    }
}

unsafe fn get_session_manager() -> Result<IAudioSessionManager2, String> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("IMMDeviceEnumerator oluşturulamadı: {e}"))?;

    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) }
        .map_err(|e| format!("Varsayılan ses çıkışı bulunamadı: {e}"))?;

    let manager: IAudioSessionManager2 = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("IAudioSessionManager2 açılamadı: {e}"))?;

    Ok(manager)
}

unsafe fn resolve_session_identity(
    control2: &IAudioSessionControl2,
) -> (String, String, Option<String>) {
    let is_system = unsafe { control2.IsSystemSoundsSession() == S_OK };
    let pid = unsafe { control2.GetProcessId().unwrap_or(0) };

    if is_system || pid == 0 {
        return (
            SYSTEM_SOUNDS_KEY.to_string(),
            "Sistem Sesleri".to_string(),
            None,
        );
    }

    let (exe_from_pid, exe_path) = match query_process_exe_info(pid) {
        Some((name, path)) => (Some(name), Some(path)),
        None => (None, None),
    };
    let session_display = unsafe {
        control2
            .GetDisplayName()
            .ok()
            .and_then(|pwstr| pwstr_to_string_and_free(pwstr))
    };

    let exe_name = exe_from_pid
        .or_else(|| {
            unsafe { control2.GetSessionIdentifier().ok() }
                .and_then(|pwstr| unsafe { pwstr_to_string_and_free(pwstr) })
                .and_then(|id| extract_exe_from_session_id(&id))
        })
        .unwrap_or_else(|| format!("pid_{pid}.exe"));

    let display_name = match session_display {
        Some(name) if !name.trim().is_empty() && !name.trim().starts_with('@') => {
            name.trim().to_string()
        }
        _ => pretty_name_from_exe(&exe_name),
    };

    (exe_name, display_name, exe_path)
}

unsafe fn pwstr_to_string_and_free(pwstr: PWSTR) -> Option<String> {
    if pwstr.is_null() {
        return None;
    }
    let result = unsafe { pwstr.to_string().ok() };
    unsafe {
        CoTaskMemFree(Some(pwstr.0 as *const core::ffi::c_void));
    }
    result
}

/// Returns the lowercase MSIX package-family name of `pid` when the process belongs to a
/// packaged (Store/MSIX) app, e.g. Apple Music. Packaged apps often start their audible DRM
/// playback helper through a broker, which breaks the parent/child process chain; matching
/// sessions by package family still links them to the main app's card and volume commands.
/// Non-packaged processes fail the probe cheaply and yield `None`.
fn process_package_family(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let result = (|| {
        let mut len: u32 = 0;
        // Probe: expect ERROR_MORE_DATA with the character count (including NUL).
        let _ = unsafe { GetPackageFamilyName(handle, &mut len, None) };
        if len < 2 {
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        let mut len2: u32 = len;
        let status =
            unsafe { GetPackageFamilyName(handle, &mut len2, Some(PWSTR(buf.as_mut_ptr()))) };
        if status != ERROR_SUCCESS || len2 < 2 {
            return None;
        }
        let family = String::from_utf16_lossy(&buf[..(len2 as usize) - 1])
            .trim()
            .to_ascii_lowercase();
        if family.is_empty() {
            None
        } else {
            Some(family)
        }
    })();
    let _ = unsafe { CloseHandle(handle) };
    result
}

fn query_process_exe_info(pid: u32) -> Option<(String, String)> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
        .is_ok();
        let _ = CloseHandle(handle);

        if !ok || size == 0 {
            return None;
        }

        let full_path = String::from_utf16_lossy(&buf[..size as usize]);
        let file_name = Path::new(&full_path)
            .file_name()?
            .to_string_lossy()
            .into_owned();
        Some((file_name, full_path))
    }
}

fn extract_exe_from_session_id(session_id: &str) -> Option<String> {
    // Typical format: {0.0.0.00000000}.{guid}|\Device\HarddiskVolume3\...\app.exe%b{guid}
    let path_part = session_id.split('|').nth(1)?;
    let before_percent = path_part.split('%').next()?;
    let file_name = Path::new(before_percent).file_name()?.to_string_lossy();
    if file_name.is_empty() {
        None
    } else {
        Some(file_name.into_owned())
    }
}

pub fn pretty_name_from_exe(exe_name: &str) -> String {
    if exe_name.eq_ignore_ascii_case(SYSTEM_SOUNDS_KEY) {
        return "Sistem Sesleri".to_string();
    }
    let stem = Path::new(exe_name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| exe_name.to_string());

    let mut chars = stem.chars();
    match chars.next() {
        None => exe_name.to_string(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

/// Snapshot of process id -> parent process id, used to walk process trees.
fn parent_process_map() -> HashMap<u32, u32> {
    let mut parents = HashMap::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return parents;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    parents
}

/// Returns the MSIX package family names of all running processes whose exe name matches
/// `target_exe` (case-insensitively). Used as a fallback when a store app has no audio session
/// of its own (e.g. AppleMusic.exe delegating audio to AMPLibraryAgent.exe).
pub(crate) fn process_families_for_exe(target_exe: &str) -> HashSet<String> {
    let mut families = HashSet::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return families;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                if entry.th32ProcessID != 0 {
                    let len = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let exe_name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                    if exe_name.eq_ignore_ascii_case(target_exe) {
                        if let Some(fam) = process_package_family(entry.th32ProcessID) {
                            families.insert(fam);
                        }
                    }
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    families
}

/// True when `pid` is in the same process tree (ancestor/descendant pair) as any pid in
/// `other_pids`. Some apps (e.g. Apple Music with DRM playback) play audio from a helper
/// process — often a child, sometimes a parent — while the main process' session stays
/// Inactive; linking the ancestor/descendant pair keeps the card active (and lets the
/// volume/mute commands reach the audible stream) without merging unrelated apps that
/// merely share the same root (explorer.exe).
fn pid_linked_to_any(
    pid: u32,
    other_pids: &HashSet<u32>,
    parents: &HashMap<u32, u32>,
) -> bool {
    if pid == 0 {
        return false;
    }
    // An ancestor (or the pid itself) is in `other_pids`.
    let mut current = pid;
    for _ in 0..16 {
        if current == 0 {
            break;
        }
        if other_pids.contains(&current) {
            return true;
        }
        match parents.get(&current) {
            Some(&parent) if parent != current => current = parent,
            _ => break,
        }
    }
    // A descendant is in `other_pids`: walk each of them up looking for `pid`.
    for &other in other_pids {
        let mut current = other;
        for _ in 0..16 {
            match parents.get(&current) {
                Some(&parent) if parent != current && parent != 0 => {
                    if parent == pid {
                        return true;
                    }
                    current = parent;
                }
                _ => break,
            }
        }
    }
    false
}

/// True when `pid` shares a process tree (ancestor or descendant link) with any active session.
fn pid_linked_to_active(pid: u32, active_pids: &HashSet<u32>, parents: &HashMap<u32, u32>) -> bool {
    pid_linked_to_any(pid, active_pids, parents)
}

/// Expands `matched` (pids whose process matches the requested executable) with every pid in
/// `all_pids` that is tree-connected to a MATCHED pid. Pairwise linkage only: sharing a root
/// such as explorer.exe is not enough.
fn linked_pids_to_targets(
    matched: &HashSet<u32>,
    all_pids: &[u32],
    parents: &HashMap<u32, u32>,
) -> HashSet<u32> {
    let mut linked = matched.clone();
    for &pid in all_pids {
        if linked.contains(&pid) {
            continue;
        }
        if pid_linked_to_any(pid, matched, parents) {
            linked.insert(pid);
        }
    }
    linked
}

unsafe fn list_audio_sessions_com() -> Result<Vec<AudioAppSession>, String> {
    let manager = unsafe { get_session_manager()? };
    let session_enum = unsafe { manager.GetSessionEnumerator() }
        .map_err(|e| format!("Ses oturumları listelenemedi: {e}"))?;
    let count = unsafe { session_enum.GetCount() }
        .map_err(|e| format!("Ses oturum sayısı alınamadı: {e}"))?;

    struct RawSession {
        exe_name: String,
        display_name: String,
        volume: f32,
        muted: bool,
        active: bool,
        pid: u32,
        package_family: Option<String>,
    }

    let mut raw: Vec<RawSession> = Vec::new();
    let mut active_pids: HashSet<u32> = HashSet::new();
    let mut active_families: HashSet<String> = HashSet::new();

    for i in 0..count {
        let Ok(control) = (unsafe { session_enum.GetSession(i) }) else {
            continue;
        };
        let Ok(state) = (unsafe { control.GetState() }) else {
            continue;
        };
        if state == AudioSessionStateExpired {
            continue;
        }

        let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
            continue;
        };
        let Ok(simple_vol) = control.cast::<ISimpleAudioVolume>() else {
            continue;
        };

        let (exe_name, display_name, _) = unsafe { resolve_session_identity(&control2) };
        let pid = unsafe { control2.GetProcessId().unwrap_or(0) };
        let package_family = process_package_family(pid);
        let linear_vol = unsafe { simple_vol.GetMasterVolume().unwrap_or(1.0) }.clamp(0.0, 1.0);
        let volume = linear_to_perceptual(linear_vol);
        let muted = unsafe { simple_vol.GetMute().map(|b| b.as_bool()).unwrap_or(false) };
        let is_active = state == AudioSessionStateActive;
        if is_active {
            if pid != 0 {
                active_pids.insert(pid);
            }
            if let Some(ref fam) = package_family {
                active_families.insert(fam.clone());
            }
        }

        raw.push(RawSession {
            exe_name,
            display_name,
            volume,
            muted,
            active: is_active,
            pid,
            package_family,
        });
    }

    // Map inactive sessions to Active when a process in the SAME tree (ancestor or descendant,
    // see pid_linked_to_active) is playing audio — e.g. Apple Music's DRM helper process.
    let parents = if raw.iter().any(|r| !r.active) {
        parent_process_map()
    } else {
        HashMap::new()
    };

    let mut grouped: BTreeMap<String, AudioAppSession> = BTreeMap::new();

    for session in raw {
        let tree_active =
            session.pid != 0 && pid_linked_to_active(session.pid, &active_pids, &parents);
        let family_active = !session.exe_name.eq_ignore_ascii_case("explorer.exe")
            && session.exe_name != SYSTEM_SOUNDS_KEY
            && session
                .package_family
                .as_ref()
                .is_some_and(|fam| active_families.contains(fam));
        let is_active = session.active || tree_active || family_active;
        let key = session.exe_name.to_ascii_lowercase();
        grouped
            .entry(key)
            .and_modify(|entry| {
                entry.session_count += 1;
                if entry.package_family.is_none() {
                    entry.package_family = session.package_family.clone();
                }
                if is_active && !entry.active {
                    entry.active = true;
                    entry.volume = session.volume;
                    entry.muted = session.muted;
                }
            })
            .or_insert(AudioAppSession {
                exe_name: session.exe_name,
                display_name: session.display_name,
                volume: session.volume,
                muted: session.muted,
                active: is_active,
                session_count: 1,
                package_family: session.package_family,
            });
    }

    let mut sessions: Vec<AudioAppSession> = grouped.into_values().collect();
    sessions.sort_by(|a, b| {
        let a_sys = a.exe_name == SYSTEM_SOUNDS_KEY;
        let b_sys = b.exe_name == SYSTEM_SOUNDS_KEY;
        a_sys
            .cmp(&b_sys)
            .then_with(|| b.active.cmp(&a.active))
            .then_with(|| {
                a.display_name
                    .to_ascii_lowercase()
                    .cmp(&b.display_name.to_ascii_lowercase())
            })
    });

    Ok(sessions)
}

struct MixerSession {
    pid: u32,
    active: bool,
    exe_name: String,
    display_name: String,
    exe_path: Option<String>,
    package_family: Option<String>,
    simple_vol: ISimpleAudioVolume,
}

/// Enumerates non-expired audio sessions belonging to `target_exe`, plus every session whose
/// process is tree-connected (ancestor or descendant pair) to a matched session's process. This
/// is what makes volume/mute commands reach the audible DRM helper stream behind a silent main
/// process (e.g. Apple Music). A session is never returned twice.
unsafe fn collect_target_sessions(
    session_enum: &IAudioSessionEnumerator,
    target_exe: &str,
) -> Vec<MixerSession> {
    let count = match unsafe { session_enum.GetCount() } {
        Ok(count) => count,
        Err(_) => return Vec::new(),
    };

    let mut sessions: Vec<MixerSession> = Vec::new();
    let mut matched_pids: HashSet<u32> = HashSet::new();
    let mut target_families: HashSet<String> = HashSet::new();

    for i in 0..count {
        let Ok(control) = (unsafe { session_enum.GetSession(i) }) else {
            continue;
        };
        let Ok(state) = (unsafe { control.GetState() }) else {
            continue;
        };
        if state == AudioSessionStateExpired {
            continue;
        }
        let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
            continue;
        };
        let Ok(simple_vol) = control.cast::<ISimpleAudioVolume>() else {
            continue;
        };
        let (exe_name, display_name, exe_path) = unsafe { resolve_session_identity(&control2) };
        let pid = unsafe { control2.GetProcessId().unwrap_or(0) };
        let package_family = process_package_family(pid);
        if exe_name.eq_ignore_ascii_case(target_exe) {
            if pid != 0 {
                matched_pids.insert(pid);
            }
            if let Some(ref fam) = package_family {
                target_families.insert(fam.clone());
            }
        }
        sessions.push(MixerSession {
            pid,
            active: state == AudioSessionStateActive,
            exe_name,
            display_name,
            exe_path,
            package_family,
            simple_vol,
        });
    }

    if matched_pids.is_empty() {
        // No session carries the requested exe name. Store apps (e.g. AppleMusic.exe) can
        // delegate audio to a helper (AMPLibraryAgent.exe) in the same MSIX package family
        // without keeping any session of their own, so fall back to matching by package family
        // of any running process with `target_exe`.
        let fallback_families = process_families_for_exe(target_exe);
        if fallback_families.is_empty() {
            return Vec::new();
        }
        return sessions
            .into_iter()
            .filter(|session| {
                session.pid != 0
                    && !session.exe_name.eq_ignore_ascii_case("explorer.exe")
                    && session.exe_name != SYSTEM_SOUNDS_KEY
                    && session
                        .package_family
                        .as_ref()
                        .is_some_and(|fam| fallback_families.contains(fam))
            })
            .collect();
    }

    let all_pids: Vec<u32> = sessions.iter().map(|s| s.pid).filter(|p| *p != 0).collect();
    let parents = parent_process_map();
    let linked = linked_pids_to_targets(&matched_pids, &all_pids, &parents);

    // Deterministic order: sessions that actually carry the requested exe name come first, so
    // callers reading `sessions[0]` always report the user's app (not a helper process) as the
    // display name / executable path in tray notifications.
    let mut ordered: Vec<MixerSession> = Vec::with_capacity(sessions.len());
    let mut extras: Vec<MixerSession> = Vec::new();
    for session in sessions {
        if session.exe_name.eq_ignore_ascii_case(target_exe) {
            ordered.push(session);
        } else if session.pid != 0
            // Never pull in the shared shell root (explorer.exe) or system sounds.
            && !session.exe_name.eq_ignore_ascii_case("explorer.exe")
            && session.exe_name != SYSTEM_SOUNDS_KEY
        {
            let tree_linked = linked.contains(&session.pid);
            let family_linked = !tree_linked
                && session
                    .package_family
                    .as_ref()
                    .is_some_and(|fam| target_families.contains(fam));
            if tree_linked || family_linked {
                extras.push(session);
            }
        }
    }
    ordered.extend(extras);
    ordered
}

fn resolve_display_name(sessions: &[MixerSession], target_exe: &str) -> String {
    sessions
        .iter()
        .find(|s| s.exe_name.eq_ignore_ascii_case(target_exe))
        .map(|s| s.display_name.clone())
        .unwrap_or_else(|| pretty_name_from_exe(target_exe))
}

unsafe fn adjust_app_volume_com(
    target_exe: &str,
    delta: f32,
) -> Result<Option<VolumeChangeResult>, String> {
    let manager = unsafe { get_session_manager()? };
    let session_enum = unsafe { manager.GetSessionEnumerator() }
        .map_err(|e| format!("Ses oturumları listelenemedi: {e}"))?;

    let sessions = unsafe { collect_target_sessions(&session_enum, target_exe) };
    if sessions.is_empty() {
        return Ok(None);
    }

    // Prefer an Active session as the reference so relative deltas start from the audible stream.
    let mut base_volume: Option<f32> = None;
    let mut was_muted = false;
    for session in &sessions {
        if base_volume.is_none() || session.active {
            base_volume = Some(unsafe { session.simple_vol.GetMasterVolume().unwrap_or(1.0) });
            was_muted = unsafe {
                session.simple_vol.GetMute().map(|b| b.as_bool()).unwrap_or(false)
            };
        }
    }

    let current_linear = base_volume.unwrap_or(1.0).clamp(0.0, 1.0);
    let current_perceptual = linear_to_perceptual(current_linear);
    let new_perceptual = ((current_perceptual + delta) * 100.0)
        .round()
        .clamp(0.0, 100.0)
        / 100.0;
    let new_linear = perceptual_to_linear(new_perceptual);
    let unmute = delta > 0.0 && was_muted;
    let final_muted = if unmute { false } else { was_muted };

    let display_name = resolve_display_name(&sessions, target_exe);
    let exe_path = sessions.iter().find_map(|s| s.exe_path.clone());

    for session in &sessions {
        let _ = unsafe { session.simple_vol.SetMasterVolume(new_linear, std::ptr::null()) };
        if unmute {
            let _ = unsafe { session.simple_vol.SetMute(false, std::ptr::null()) };
        }
    }

    Ok(Some(VolumeChangeResult {
        exe_path,
        display_name,
        new_volume: new_perceptual,
        muted: final_muted,
    }))
}

unsafe fn toggle_app_mute_com(target_exe: &str) -> Result<Option<VolumeChangeResult>, String> {
    let manager = unsafe { get_session_manager()? };
    let session_enum = unsafe { manager.GetSessionEnumerator() }
        .map_err(|e| format!("Ses oturumları listelenemedi: {e}"))?;

    let sessions = unsafe { collect_target_sessions(&session_enum, target_exe) };
    if sessions.is_empty() {
        return Ok(None);
    }

    let mut base_volume: Option<f32> = None;
    let mut was_muted = false;
    for session in &sessions {
        if base_volume.is_none() || session.active {
            base_volume = Some(unsafe { session.simple_vol.GetMasterVolume().unwrap_or(1.0) });
            was_muted = unsafe {
                session.simple_vol.GetMute().map(|b| b.as_bool()).unwrap_or(false)
            };
        }
    }

    let next_muted = !was_muted;
    let linear_vol = base_volume.unwrap_or(1.0).clamp(0.0, 1.0);
    let volume = linear_to_perceptual(linear_vol);
    let display_name = resolve_display_name(&sessions, target_exe);
    let exe_path = sessions.iter().find_map(|s| s.exe_path.clone());

    for session in &sessions {
        let _ = unsafe { session.simple_vol.SetMute(next_muted, std::ptr::null()) };
    }

    Ok(Some(VolumeChangeResult {
        exe_path,
        display_name,
        new_volume: volume,
        muted: next_muted,
    }))
}

unsafe fn set_app_volume_com(target_exe: &str, volume: f32) -> Result<bool, String> {
    let manager = unsafe { get_session_manager()? };
    let session_enum = unsafe { manager.GetSessionEnumerator() }
        .map_err(|e| format!("Ses oturumları listelenemedi: {e}"))?;

    let sessions = unsafe { collect_target_sessions(&session_enum, target_exe) };
    if sessions.is_empty() {
        return Ok(false);
    }

    let linear = perceptual_to_linear(volume);
    let mut updated = false;
    for session in &sessions {
        let _ = unsafe { session.simple_vol.SetMasterVolume(linear, std::ptr::null()) };
        updated = true;
    }

    Ok(updated)
}

unsafe fn set_app_mute_com(target_exe: &str, muted: bool) -> Result<bool, String> {
    let manager = unsafe { get_session_manager()? };
    let session_enum = unsafe { manager.GetSessionEnumerator() }
        .map_err(|e| format!("Ses oturumları listelenemedi: {e}"))?;

    let sessions = unsafe { collect_target_sessions(&session_enum, target_exe) };
    if sessions.is_empty() {
        return Ok(false);
    }

    let mut updated = false;
    for session in &sessions {
        let _ = unsafe { session.simple_vol.SetMute(muted, std::ptr::null()) };
        updated = true;
    }

    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pretty_name_formats_exe_names() {
        assert_eq!(pretty_name_from_exe("spotify.exe"), "Spotify");
        assert_eq!(pretty_name_from_exe("Discord.exe"), "Discord");
        assert_eq!(pretty_name_from_exe(SYSTEM_SOUNDS_KEY), "Sistem Sesleri");
    }

    #[test]
    fn perceptual_volume_curve_roundtrips_cleanly() {
        assert_eq!(perceptual_to_linear(0.0), 0.0);
        assert_eq!(perceptual_to_linear(1.0), 1.0);
        // 50% perceptual should be significantly lower than 0.5 linear (~0.218)
        let mid = perceptual_to_linear(0.5);
        assert!(mid > 0.18 && mid < 0.26, "mid linear={mid}");
        for pct in 0..=100 {
            let p = pct as f32 / 100.0;
            let back = linear_to_perceptual(perceptual_to_linear(p));
            assert_eq!((back * 100.0).round() as i32, pct);
        }
    }

    #[test]
    fn wasapi_can_query_audio_sessions() {
        let controller = AudioController::spawn();
        let res = controller.list_sessions();
        controller.shutdown();
        // Should either return a session list or a clean error if no audio device is attached
        if let Ok(sessions) = res {
            for s in &sessions {
                assert!(!s.exe_name.is_empty());
                assert!((0.0..=1.0).contains(&s.volume));
            }
        }
    }
}

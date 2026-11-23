use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use windows::core::{Interface, PWSTR};
use windows::Win32::Foundation::{CloseHandle, PROPERTYKEY};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator,
    MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioProgram {
    pub pid: u32,
    pub name: String,
    pub exe: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioInputDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// Snapshot da tabela de processos: mapa `pid -> (parent_pid, exe_name)`.
pub fn snapshot_process_tree() -> HashMap<u32, (u32, String)> {
    let mut map = HashMap::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return map;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let exe = String::from_utf16_lossy(&entry.szExeFile[..end]);
                map.insert(entry.th32ProcessID, (entry.th32ParentProcessID, exe));
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    map
}

/// Lógica inversa para exclusão de múltiplos programas:
/// Dado o conjunto de PIDs com sessão de áudio ativa, o mapa `pid -> parent_pid` e os PIDs excluídos
/// (sempre incluindo o próprio NeoScreenShare), seleciona os PIDs que podem ser capturados com
/// `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE` sem nunca incluir:
/// 1. Qualquer PID excluído ou seus descendentes;
/// 2. Qualquer ancestral de um PID excluído (pois trazê-lo por árvore puxaria o som do excluído de volta);
/// 3. Duplicatas onde um PID já é descendente de outro PID selecionado.
pub fn select_include_pids(
    active_audio_pids: &[u32],
    parent_map: &HashMap<u32, u32>,
    excluded_roots: &[u32],
) -> Vec<u32> {
    let excluded_set: HashSet<u32> = excluded_roots.iter().copied().collect();

    // Coleta todos os ancestrais de qualquer PID excluído (nunca podem ser capturados por árvore)
    let mut ancestors_of_excluded = HashSet::new();
    for &ex in excluded_roots {
        let mut cur = ex;
        let mut hops = 0;
        while let Some(&parent) = parent_map.get(&cur) {
            if parent == 0 || parent == cur || hops > 64 {
                break;
            }
            ancestors_of_excluded.insert(parent);
            cur = parent;
            hops += 1;
        }
    }

    let is_descendant_of_any = |pid: u32, roots: &HashSet<u32>| -> bool {
        if roots.contains(&pid) {
            return true;
        }
        let mut cur = pid;
        let mut hops = 0;
        while let Some(&parent) = parent_map.get(&cur) {
            if parent == 0 || parent == cur || hops > 64 {
                break;
            }
            if roots.contains(&parent) {
                return true;
            }
            cur = parent;
            hops += 1;
        }
        false
    };

    // 1. Filtra candidatos seguros: não pertencem à árvore de nenhum excluído e não são ancestrais de excluídos
    let mut safe_candidates: Vec<u32> = Vec::new();
    let mut seen = HashSet::new();
    for &pid in active_audio_pids {
        if pid == 0 || !seen.insert(pid) {
            continue;
        }
        if is_descendant_of_any(pid, &excluded_set) {
            continue;
        }
        if ancestors_of_excluded.contains(&pid) {
            continue;
        }
        safe_candidates.push(pid);
    }

    // 2. Remove PIDs que já são descendentes de outro candidato selecionado (evita som duplicado)
    let candidate_set: HashSet<u32> = safe_candidates.iter().copied().collect();
    let mut final_pids = Vec::new();
    for &pid in &safe_candidates {
        let mut cur = pid;
        let mut covered_by_other = false;
        let mut hops = 0;
        while let Some(&parent) = parent_map.get(&cur) {
            if parent == 0 || parent == cur || hops > 64 {
                break;
            }
            if candidate_set.contains(&parent) {
                covered_by_other = true;
                break;
            }
            cur = parent;
            hops += 1;
        }
        if !covered_by_other {
            final_pids.push(pid);
        }
    }

    final_pids.sort_unstable();
    final_pids
}

/// Lista processos com sessão de áudio ativa no dispositivo de saída padrão (excluindo o próprio app).
pub fn list_active_audio_programs(self_pid: u32) -> Result<Vec<AudioProgram>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
        let sessions = manager.GetSessionEnumerator()?;
        let count = sessions.GetCount()?;

        let proc_tree = snapshot_process_tree();
        let parent_map: HashMap<u32, u32> =
            proc_tree.iter().map(|(&pid, &(ppid, _))| (pid, ppid)).collect();
        let self_roots = HashSet::from([self_pid]);

        let mut seen_exe: HashMap<String, AudioProgram> = HashMap::new();
        for i in 0..count {
            let Ok(ctrl) = sessions.GetSession(i) else {
                continue;
            };
            let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(pid) = ctrl2.GetProcessId() else {
                continue;
            };
            if pid == 0 || is_in_tree(pid, &parent_map, &self_roots) {
                continue;
            }
            let exe = proc_tree
                .get(&pid)
                .map(|(_, e)| e.clone())
                .or_else(|| query_process_exe_name(pid))
                .unwrap_or_else(|| format!("PID {pid}"));

            let display = exe
                .strip_suffix(".exe")
                .or_else(|| exe.strip_suffix(".EXE"))
                .unwrap_or(&exe)
                .to_string();

            seen_exe.entry(exe.to_lowercase()).or_insert(AudioProgram {
                pid,
                name: display,
                exe,
            });
        }

        let mut list: Vec<AudioProgram> = seen_exe.into_values().collect();
        list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(list)
    }
}

/// Lista PIDs brutos atualmente com sessão de áudio ativa.
pub fn list_active_audio_pids() -> Result<Vec<u32>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
        let sessions = manager.GetSessionEnumerator()?;
        let count = sessions.GetCount()?;

        let mut pids = Vec::new();
        for i in 0..count {
            if let Ok(ctrl) = sessions.GetSession(i) {
                if let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() {
                    if let Ok(pid) = ctrl2.GetProcessId() {
                        if pid != 0 {
                            pids.push(pid);
                        }
                    }
                }
            }
        }
        Ok(pids)
    }
}

/// Lista microfones ativos disponíveis no Windows.
pub fn list_input_devices() -> Result<Vec<AudioInputDevice>> {
    // PKEY_Device_FriendlyName = {a45c254e-df1c-4efd-8020-67d146a850e0}, pid 14
    const PKEY_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: windows::core::GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;

        let default_id = enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .ok()
            .and_then(|d| d.GetId().ok())
            .and_then(|pw| pw.to_string().ok());

        let collection = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
        let count = collection.GetCount()?;
        let mut out = Vec::new();

        for i in 0..count {
            let Ok(dev) = collection.Item(i) else {
                continue;
            };
            let Ok(id_pw) = dev.GetId() else {
                continue;
            };
            let Ok(id) = id_pw.to_string() else {
                continue;
            };

            let name = dev
                .OpenPropertyStore(windows::Win32::System::Com::STGM_READ)
                .ok()
                .and_then(|store| store.GetValue(&PKEY_FRIENDLY_NAME).ok())
                .map(|val| val.to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("Microfone {}", i + 1));

            let is_default = default_id.as_deref() == Some(id.as_str());
            out.push(AudioInputDevice {
                id,
                name,
                is_default,
            });
        }

        out.sort_by_key(|d| !d.is_default);
        Ok(out)
    }
}

fn is_in_tree(pid: u32, parent_map: &HashMap<u32, u32>, roots: &HashSet<u32>) -> bool {
    if roots.contains(&pid) {
        return true;
    }
    let mut cur = pid;
    let mut hops = 0;
    while let Some(&parent) = parent_map.get(&cur) {
        if parent == 0 || parent == cur || hops > 64 {
            break;
        }
        if roots.contains(&parent) {
            return true;
        }
        cur = parent;
        hops += 1;
    }
    false
}

fn query_process_exe_name(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        full.rsplit(['\\', '/']).next().map(|s| s.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverse_multi_exclusion_never_includes_excluded_descendants_or_ancestors() {
        // Árvore:
        // 10 (explorer) -> 100 (NeoScreenShare) -> 101 (WebView2)
        // 10 (explorer) -> 200 (Discord) -> 201 (Discord audio child)
        // 10 (explorer) -> 300 (Game) -> 301 (Game audio helper)
        // 10 (explorer) -> 400 (Spotify)
        let mut parents = HashMap::new();
        parents.insert(100, 10);
        parents.insert(101, 100);
        parents.insert(200, 10);
        parents.insert(201, 200);
        parents.insert(300, 10);
        parents.insert(301, 300);
        parents.insert(400, 10);

        let active = vec![10, 101, 201, 300, 301, 400];
        // Excluímos NeoScreenShare (100) e Discord (200)
        let selected = select_include_pids(&active, &parents, &[100, 200]);

        // 10 (explorer) é ancestral de excluídos -> NÃO pode entrar!
        // 101 é filho de 100 (excluído) -> NÃO pode entrar!
        // 201 é filho de 200 (excluído) -> NÃO pode entrar!
        // 301 é filho de 300 (já selecionado) -> deduplicado para não duplicar som!
        // Restam exatamente 300 (Game) e 400 (Spotify).
        assert_eq!(selected, vec![300, 400]);
    }
}

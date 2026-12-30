//! AppContainer + Job Object launcher (spike).
//! Port of CS3D `isolate/AppContainerLauncher.kt` (GPL-3.0, https://github.com/... cs3d @155543e);
//! reuse permitted per docs/PERMISSIONS.md. Child inherits this process's stdin/stdout/stderr.
//! Usage: ac-launch [--ro PATH]... [--rw PATH]... [--mem-mb N] [--env K=V]... -- program args...
use std::{ffi::c_void, mem::size_of, path::Path, ptr};
use windows::core::{Result, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::*;
use windows::Win32::Security::Isolation::*;
use windows::Win32::Security::*;
use windows::Win32::System::Console::*;
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Threading::*;

fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }

const INTERNET_CLIENT: &str = "S-1-15-3-1";
const READ_EXECUTE: u32 = 0x1200A9;
const MODIFY: u32 = 0x1301BF;
// Same mitigation bits as CS3D (extension points, remote/low-IL images, System32 DLL search, ASLR, heap termination, no non-system fonts).
const MITIGATIONS: u64 = (1 << 32) | (1 << 52) | (1 << 56) | (2 << 24) | (1 << 8) | (1 << 12) | (1 << 16) | (1 << 20) | (1 << 48) | (1 << 60);

unsafe fn sid_from_str(s: &str) -> Result<PSID> {
    let w = wide(s);
    let mut p = PSID::default();
    ConvertStringSidToSidW(PCWSTR(w.as_ptr()), &mut p)?;
    Ok(p)
}

unsafe fn container(name: &str) -> Result<PSID> {
    let cap = sid_from_str(INTERNET_CLIENT)?;
    let caps = [SID_AND_ATTRIBUTES { Sid: cap, Attributes: 4 /* SE_GROUP_ENABLED */ }];
    let n = wide(name);
    let d = wide("TurkoStream extensions");
    let res = match CreateAppContainerProfile(PCWSTR(n.as_ptr()), PCWSTR(d.as_ptr()), PCWSTR(d.as_ptr()), Some(&caps)) {
        Ok(sid) => Ok(sid),
        Err(_) => DeriveAppContainerSidFromAppContainerName(PCWSTR(n.as_ptr())),
    };
    let _ = LocalFree(Some(HLOCAL(cap.0)));
    res
}

/// True when `acl` already contains a non-inherit-only ALLOW ACE for `sid`
/// covering `want_mask` (and object+container inheritance for directories).
/// Avoids rewriting NTFS DACLs across the whole directory tree on every launch.
unsafe fn has_grant(acl: *const ACL, sid: PSID, want_mask: u32, is_dir: bool) -> bool {
    if acl.is_null() {
        return false;
    }
    let mut info = ACL_SIZE_INFORMATION::default();
    if GetAclInformation(acl, &mut info as *mut _ as *mut c_void, size_of::<ACL_SIZE_INFORMATION>() as u32, AclSizeInformation).is_err() {
        return false;
    }
    let want_inh: u8 = if is_dir { 3 } else { 0 }; // OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
    for i in 0..info.AceCount {
        let mut ptr: *mut c_void = ptr::null_mut();
        if GetAce(acl, i, &mut ptr).is_err() || ptr.is_null() {
            continue;
        }
        let hdr = &*(ptr as *const ACE_HEADER);
        if hdr.AceType != 0 {
            // ACCESS_ALLOWED_ACE_TYPE == 0
            continue;
        }
        if (hdr.AceFlags & 0x08) != 0 {
            // INHERIT_ONLY_ACE does not apply to the directory itself.
            continue;
        }
        let ace = &*(ptr as *const ACCESS_ALLOWED_ACE);
        if (ace.Mask & want_mask) != want_mask || (hdr.AceFlags & want_inh) != want_inh {
            continue;
        }
        let ace_sid = PSID(&ace.SidStart as *const u32 as *mut c_void);
        if EqualSid(ace_sid, sid).is_ok() {
            return true;
        }
    }
    false
}

unsafe fn grant(sid: PSID, path: &str, write: bool) -> std::result::Result<(), String> {
    let p = Path::new(path);
    if !p.exists() { return Err(format!("yok: {path}")); }
    let is_dir = p.is_dir();
    let want_mask = if write { MODIFY } else { READ_EXECUTE };
    let name = wide(path);
    let mut old: *mut ACL = ptr::null_mut();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let r = GetNamedSecurityInfoW(PCWSTR(name.as_ptr()), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(&mut old), None, &mut sd);
    if r != ERROR_SUCCESS { return Err(format!("GetNamedSecurityInfo {path}: {}", r.0)); }
    if has_grant(old, sid, want_mask, is_dir) {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        return Ok(());
    }
    let ea = EXPLICIT_ACCESS_W {
        grfAccessPermissions: want_mask,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: ACE_FLAGS(if is_dir { 3 } else { 0 }),
        Trustee: TRUSTEE_W { TrusteeForm: TRUSTEE_IS_SID, TrusteeType: TRUSTEE_IS_UNKNOWN, ptstrName: PWSTR(sid.0 as *mut u16), ..Default::default() },
    };
    let mut newacl: *mut ACL = ptr::null_mut();
    let r = SetEntriesInAclW(Some(&[ea]), Some(old), &mut newacl);
    if r != ERROR_SUCCESS { let _ = LocalFree(Some(HLOCAL(sd.0))); return Err(format!("SetEntriesInAcl: {}", r.0)); }
    let r = SetNamedSecurityInfoW(PCWSTR(name.as_ptr()), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION, Some(PSID::default()), Some(PSID::default()), Some(newacl), None);
    let _ = LocalFree(Some(HLOCAL(newacl as *mut c_void)));
    let _ = LocalFree(Some(HLOCAL(sd.0)));
    if r != ERROR_SUCCESS { return Err(format!("SetNamedSecurityInfo {path}: {}", r.0)); }
    Ok(())
}

unsafe fn job(mem: usize) -> Result<HANDLE> {
    let job = CreateJobObjectW(None, PCWSTR::null())?;
    let mut lim = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // KILL_ON_JOB_CLOSE | ACTIVE_PROCESS(1) | PROCESS_MEMORY | DIE_ON_UNHANDLED_EXCEPTION | PRIORITY_CLASS(below-normal)
    lim.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION | JOB_OBJECT_LIMIT_PRIORITY_CLASS;
    lim.BasicLimitInformation.ActiveProcessLimit = 1;
    lim.BasicLimitInformation.PriorityClass = 0x4000; // BELOW_NORMAL_PRIORITY_CLASS
    lim.ProcessMemoryLimit = mem;
    SetInformationJobObject(job, JobObjectExtendedLimitInformation, &lim as *const _ as *const c_void, size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32)?;
    let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS { UIRestrictionsClass: JOB_OBJECT_UILIMIT(0xFF) };
    SetInformationJobObject(job, JobObjectBasicUIRestrictions, &ui as *const _ as *const c_void, size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32)?;
    Ok(job)
}

fn quote(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '"']) { a.to_string() } else { format!("\"{}\"", a.replace('"', "\\\"")) }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut ro, mut rw, mut env, mut mem_mb, mut cmd) = (vec![], vec![], vec![], 2560usize, vec![]);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--ro" => ro.push(args.next().unwrap()),
            "--rw" => rw.push(args.next().unwrap()),
            "--env" => env.push(args.next().unwrap()),
            "--mem-mb" => mem_mb = args.next().unwrap().parse().unwrap(),
            "--" => { cmd = args.collect(); break; }
            _ => { eprintln!("bilinmeyen arg {a}"); std::process::exit(2); }
        }
    }
    if cmd.is_empty() { eprintln!("komut yok"); std::process::exit(2); }
    unsafe {
        let sid = container("TurkoStream.Extensions").expect("AppContainer profili");
        for p in &ro { grant(sid, p, false).unwrap_or_else(|e| { eprintln!("grant ro: {e}"); std::process::exit(3) }); }
        for p in &rw { grant(sid, p, true).unwrap_or_else(|e| { eprintln!("grant rw: {e}"); std::process::exit(3) }); }

        let (hin, hout, herr) = (GetStdHandle(STD_INPUT_HANDLE).unwrap(), GetStdHandle(STD_OUTPUT_HANDLE).unwrap(), GetStdHandle(STD_ERROR_HANDLE).unwrap());
        let cap = sid_from_str(INTERNET_CLIENT).unwrap();
        let mut caps = [SID_AND_ATTRIBUTES { Sid: cap, Attributes: 4 }];
        let sec = SECURITY_CAPABILITIES { AppContainerSid: sid, Capabilities: caps.as_mut_ptr(), CapabilityCount: 1, Reserved: 0 };
        let handles = [hin, hout, herr];
        let mitig = MITIGATIONS;

        // Only a minimal environment is passed on (the app's own may hold secrets).
        let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        let mut envv: Vec<(String, String)> = vec![("SystemRoot".into(), sysroot.clone()), ("PATH".into(), format!("{sysroot}\\system32"))];
        envv.push(("windir".into(), sysroot.clone()));
        for k in ["SystemDrive", "ComSpec", "ProgramData", "ProgramFiles", "ProgramW6432", "ALLUSERSPROFILE", "LOCALAPPDATA", "COMPUTERNAME", "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE", "OS"] {
            if let Ok(v) = std::env::var(k) { envv.push((k.into(), v)); }
        }
        for e in &env { if let Some((k, v)) = e.split_once('=') { envv.push((k.into(), v.into())); } }
        envv.sort_by_key(|(k, _)| k.to_lowercase());
        let mut block: Vec<u16> = vec![];
        for (k, v) in &envv { block.extend(format!("{k}={v}").encode_utf16()); block.push(0); }
        block.push(0);

        let cmdline = cmd.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ");
        let mut cmdw = wide(&cmdline);
        let cwd = wide(rw.first().map(String::as_str).unwrap_or("."));

        let mut created = None;
        for count in [3u32, 2] {
            let mut size = 0usize;
            let _ = InitializeProcThreadAttributeList(None, count, Some(0), &mut size);
            let mut buf = vec![0u8; size];
            let list = LPPROC_THREAD_ATTRIBUTE_LIST(buf.as_mut_ptr() as *mut c_void);
            InitializeProcThreadAttributeList(Some(list), count, Some(0), &mut size).expect("attr list");
            UpdateProcThreadAttribute(list, 0, 0x00020009, Some(&sec as *const _ as *const c_void), size_of::<SECURITY_CAPABILITIES>(), None, None).expect("container attr");
            UpdateProcThreadAttribute(list, 0, 0x00020002, Some(handles.as_ptr() as *const c_void), size_of::<HANDLE>() * 3, None, None).expect("handle list");
            if count == 3 {
                UpdateProcThreadAttribute(list, 0, 0x00020007, Some(&mitig as *const _ as *const c_void), 8, None, None).expect("mitigation");
            }
            let mut si = STARTUPINFOEXW::default();
            si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            si.StartupInfo.hStdInput = hin; si.StartupInfo.hStdOutput = hout; si.StartupInfo.hStdError = herr;
            si.lpAttributeList = list;
            let mut pi = PROCESS_INFORMATION::default();
            let r = CreateProcessW(PCWSTR::null(), Some(PWSTR(cmdw.as_mut_ptr())), None, None, true,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
                Some(block.as_ptr() as *const c_void), PCWSTR(cwd.as_ptr()), &si.StartupInfo, &mut pi);
            DeleteProcThreadAttributeList(list);
            match r { Ok(()) => { if count == 2 { eprintln!("[ac-launch] mitigation policy olmadan başlatıldı"); } created = Some(pi); break; }
                      Err(e) => eprintln!("[ac-launch] CreateProcess (attr={count}) hata: {e}") }
        }
        let pi = created.unwrap_or_else(|| {
            let _ = LocalFree(Some(HLOCAL(cap.0)));
            let _ = FreeSid(sid);
            std::process::exit(4)
        });
        let _ = LocalFree(Some(HLOCAL(cap.0)));
        let _ = FreeSid(sid);
        let j = job(mem_mb * 1024 * 1024).expect("job");
        AssignProcessToJobObject(j, pi.hProcess).expect("job assign");
        ResumeThread(pi.hThread);
        let _ = CloseHandle(pi.hThread);
        WaitForSingleObject(pi.hProcess, INFINITE);
        let mut code = 0u32;
        let _ = GetExitCodeProcess(pi.hProcess, &mut code);
        let _ = CloseHandle(pi.hProcess);
        let _ = CloseHandle(j);
        std::process::exit(code as i32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_is_idempotent_and_detects_missing_write_mask() {
        let dir = std::env::temp_dir().join(format!("ks-acl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.to_string_lossy().to_string();
        unsafe {
            let sid = container("TurkoStream.Extensions").expect("AppContainer SID");
            let name = wide(&path);
            let check = |mask: u32| -> bool {
                let mut old: *mut ACL = ptr::null_mut();
                let mut sd = PSECURITY_DESCRIPTOR::default();
                let r = GetNamedSecurityInfoW(PCWSTR(name.as_ptr()), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(&mut old), None, &mut sd);
                assert_eq!(r, ERROR_SUCCESS);
                let ok = has_grant(old, sid, mask, true);
                let _ = LocalFree(Some(HLOCAL(sd.0)));
                ok
            };
            assert!(!check(READ_EXECUTE), "fresh temp dir must not already have AppContainer grant");
            grant(sid, &path, false).expect("grant ro");
            assert!(check(READ_EXECUTE), "ro grant must be detected");
            assert!(!check(MODIFY), "ro grant must not satisfy rw check");
            // Second ro grant hits the fast-path skip without error.
            grant(sid, &path, false).expect("idempotent ro");
            grant(sid, &path, true).expect("grant rw");
            assert!(check(MODIFY), "rw grant must be detected");
            assert!(check(READ_EXECUTE), "rw grant also covers ro");
            let _ = FreeSid(sid);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

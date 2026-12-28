use anyhow::{Context, Result, anyhow, ensure};
use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK},
    System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
    UI::{
        Shell::{
            BIF_EDITBOX, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, SHBrowseForFolderW,
            SHGetPathFromIDListW, ShellExecuteW,
        },
        WindowsAndMessaging::SW_SHOWNORMAL,
    },
};

const APPLE_DEVICES_STORE_URI: &str = "ms-windows-store://pdp/?productid=9NP83LWLPZ9K";
const APPLE_DEVICES_WEB_URL: &str = "https://apps.microsoft.com/detail/9np83lwlpz9k";
const APPLE_ITUNES_WIN64_URL: &str = "https://www.apple.com/itunes/download/win64";
const WINGET_APPLE_ITUNES_ID: &str = "Apple.iTunes";
const APPLE_USB_SERVICE_NAME: &str = "Apple Mobile Device Service";
const AMDS_MSI_NAME: &str = "AppleMobileDeviceSupport64.msi";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreAvailability {
    Available,
    UacDisabled,
    BuiltinAdminBlocked,
    PolicyDisabled,
    StoreNotRegistered,
}

impl StoreAvailability {
    pub fn reason(self) -> Option<&'static str> {
        match self {
            Self::Available => None,
            Self::UacDisabled => {
                Some("检测到当前系统已禁用 UAC（EnableLUA=0），微软商店无法打开。")
            }
            Self::BuiltinAdminBlocked => {
                Some("检测到当前为内置管理员账户且未开启管理员批准模式，微软商店无法打开。")
            }
            Self::PolicyDisabled => {
                Some("检测到系统策略已禁用微软商店（RemoveWindowsStore=1）。")
            }
            Self::StoreNotRegistered => {
                Some("未检测到微软商店组件（常见于 Windows LTSC / 精简版系统）。")
            }
        }
    }
}

/// Opens a native Windows folder picker dialog on a dedicated STA thread.
pub fn choose_folder(title: &str) -> Result<Option<PathBuf>> {
    let title = title.to_owned();
    std::thread::spawn(move || choose_folder_sta(&title))
        .join()
        .map_err(|_| anyhow!("文件夹选择窗口线程异常退出。"))?
}

fn choose_folder_sta(title: &str) -> Result<Option<PathBuf>> {
    let hr = unsafe { CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    let should_uninit = hr == S_OK || hr == S_FALSE;
    if hr != S_OK && hr != S_FALSE && hr != RPC_E_CHANGED_MODE {
        return Err(anyhow!("无法初始化 Windows 文件夹选择组件（{hr:#x}）。"));
    }

    let result = (|| {
        let title_wide: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
        let mut display_name = vec![0u16; 260];
        let bi = BROWSEINFOW {
            hwndOwner: ptr::null_mut(),
            pidlRoot: ptr::null_mut(),
            pszDisplayName: display_name.as_mut_ptr(),
            lpszTitle: title_wide.as_ptr(),
            ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_EDITBOX,
            lpfn: None,
            lParam: 0,
            iImage: 0,
        };
        let pidl = unsafe { SHBrowseForFolderW(&bi) };
        if pidl.is_null() {
            return Ok(None);
        }
        let mut path_buf = vec![0u16; 32_768];
        let ok = unsafe { SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr()) };
        unsafe { CoTaskMemFree(pidl.cast()) };
        if ok == 0 {
            return Err(anyhow!("未能读取所选文件夹路径。"));
        }
        let len = path_buf
            .iter()
            .position(|ch| *ch == 0)
            .unwrap_or(path_buf.len());
        Ok(Some(PathBuf::from(OsString::from_wide(&path_buf[..len]))))
    })();

    if should_uninit {
        unsafe { CoUninitialize() };
    }
    result
}

/// Launches a URL or Windows protocol URI in the default browser / shell handler.
pub fn open_url(target: &str) -> Result<()> {
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let target_wide: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();
    let ret = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb.as_ptr(),
            target_wide.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    ensure!(
        (ret as isize) > 32,
        "无法自动打开链接（{target}），请手动复制到浏览器打开。"
    );
    Ok(())
}

/// Runs a Windows installer executable (handling UAC elevation via PowerShell Start-Process) and waits for exit.
pub fn run_installer_and_wait(installer: &Path, args: Option<&str>) -> Result<i32> {
    let mut cmd = std::process::Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command"]);
    if let Some(arg_str) = args.filter(|s| !s.trim().is_empty()) {
        cmd.arg("$p = Start-Process -FilePath $env:UNITY_IPA_EXEC -ArgumentList $env:UNITY_IPA_EXEC_ARGS -Wait -PassThru; exit $p.ExitCode");
        cmd.env("UNITY_IPA_EXEC_ARGS", arg_str);
    } else {
        cmd.arg("$p = Start-Process -FilePath $env:UNITY_IPA_EXEC -Wait -PassThru; exit $p.ExitCode");
    }
    cmd.env("UNITY_IPA_EXEC", installer);
    let status = cmd
        .status()
        .with_context(|| format!("无法启动安装程序 {}", installer.display()))?;
    Ok(status.code().unwrap_or(1))
}

/// Launches a desktop application without blocking.
pub fn launch_app(exe: &Path) -> Result<()> {
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let file_wide: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let ret = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb.as_ptr(),
            file_wide.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    ensure!(
        (ret as isize) > 32,
        "无法启动程序 {}。",
        exe.display()
    );
    Ok(())
}

/// Detects whether Microsoft Store is likely usable on the current Windows system.
pub fn detect_store_availability() -> StoreAvailability {
    let enable_lua = query_reg_dword(
        r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System",
        "EnableLUA",
    );
    let filter_admin_token = query_reg_dword(
        r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System",
        "FilterAdministratorToken",
    );
    let policy_removed = query_reg_dword(
        r"HKLM\SOFTWARE\Policies\Microsoft\WindowsStore",
        "RemoveWindowsStore",
    ) == Some(1)
        || query_reg_dword(
            r"HKCU\SOFTWARE\Policies\Microsoft\WindowsStore",
            "RemoveWindowsStore",
        ) == Some(1);
    let builtin_admin = is_builtin_administrator();
    let store_registered = is_store_protocol_registered();

    evaluate_store_availability(
        enable_lua,
        filter_admin_token,
        builtin_admin,
        policy_removed,
        store_registered,
    )
}

fn evaluate_store_availability(
    enable_lua: Option<u32>,
    filter_admin_token: Option<u32>,
    builtin_admin: bool,
    policy_removed: bool,
    store_registered: bool,
) -> StoreAvailability {
    if enable_lua == Some(0) {
        return StoreAvailability::UacDisabled;
    }
    if policy_removed {
        return StoreAvailability::PolicyDisabled;
    }
    if builtin_admin && filter_admin_token != Some(1) {
        return StoreAvailability::BuiltinAdminBlocked;
    }
    if !store_registered {
        return StoreAvailability::StoreNotRegistered;
    }
    StoreAvailability::Available
}

fn system32_tool(name: &str) -> PathBuf {
    if let Some(root) = env::var_os("SystemRoot") {
        let candidate = PathBuf::from(root).join("System32").join(name);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(name)
}

fn query_reg_dword(key: &str, value_name: &str) -> Option<u32> {
    let output = Command::new(system32_tool("reg.exe"))
        .args(["query", key, "/v", value_name])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_reg_dword(&text, value_name)
}

fn parse_reg_dword(output: &str, value_name: &str) -> Option<u32> {
    for line in output.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 3
            && parts[0].eq_ignore_ascii_case(value_name)
            && parts[1].eq_ignore_ascii_case("REG_DWORD")
        {
            let raw = parts[2];
            if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
                return u32::from_str_radix(hex, 16).ok();
            }
            return raw.parse::<u32>().ok();
        }
    }
    None
}

fn is_store_protocol_registered() -> bool {
    Command::new(system32_tool("reg.exe"))
        .args(["query", r"HKCR\ms-windows-store"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn is_builtin_administrator() -> bool {
    let output = match Command::new(system32_tool("whoami.exe"))
        .args(["/user", "/fo", "csv", "/nh"])
        .stderr(Stdio::null())
        .output()
    {
        Ok(out) if out.status.success() => out,
        _ => return false,
    };
    is_builtin_admin_sid(&String::from_utf8_lossy(&output.stdout))
}

fn is_builtin_admin_sid(output: &str) -> bool {
    output
        .split(|c: char| c.is_whitespace() || c == ',' || c == '"')
        .any(|token| {
            let Some(rest) = token
                .strip_prefix("S-1-5-21-")
                .or_else(|| token.strip_prefix("s-1-5-21-"))
            else {
                return false;
            };
            let Some(middle) = rest.strip_suffix("-500") else {
                return false;
            };
            !middle.is_empty() && middle.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        })
}

fn has_winget() -> bool {
    Command::new("winget.exe")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn try_start_apple_usb_service() -> bool {
    Command::new(system32_tool("sc.exe"))
        .args(["start", APPLE_USB_SERVICE_NAME])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

async fn wait_for_usbmuxd(timeout_secs: u64) -> bool {
    for attempt in 0..=timeout_secs {
        if crate::pairing::is_usbmuxd_available().await {
            return true;
        }
        if attempt < timeout_secs {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    false
}

fn is_allowed_apple_download_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "apple.com"
        || host.ends_with(".apple.com")
        || host == "cdn-apple.com"
        || host.ends_with(".cdn-apple.com")
}

fn find_embedded_cab_offset(prefix: &[u8], total_file_len: u64) -> Option<(usize, u64)> {
    // Microsoft Cabinet (CFHEADER) layout:
    //   0..4  : "MSCF"
    //   4..8  : reserved1 == 0
    //   8..12 : cbCabinet (u32 LE, total cabinet size in bytes)
    //   12..16: reserved2 == 0
    //   16..20: coffFiles (u32 LE, offset of first CFFILE, >= 36)
    //   20..24: reserved3 == 0
    //   24    : versionMinor == 3
    //   25    : versionMajor == 1
    const MIN_HEADER: usize = 36;
    if prefix.len() < MIN_HEADER {
        return None;
    }
    for offset in 0..=prefix.len() - MIN_HEADER {
        if &prefix[offset..offset + 4] != b"MSCF" {
            continue;
        }
        if prefix[offset + 4..offset + 8] != [0, 0, 0, 0]
            || prefix[offset + 12..offset + 16] != [0, 0, 0, 0]
            || prefix[offset + 20..offset + 24] != [0, 0, 0, 0]
        {
            continue;
        }
        if prefix[offset + 24] != 3 || prefix[offset + 25] != 1 {
            continue;
        }
        let cab_size = u32::from_le_bytes(prefix[offset + 8..offset + 12].try_into().ok()?) as u64;
        let coff_files =
            u32::from_le_bytes(prefix[offset + 16..offset + 20].try_into().ok()?) as u64;
        let remaining = total_file_len.saturating_sub(offset as u64);
        if cab_size >= 1024 && cab_size <= remaining && coff_files >= MIN_HEADER as u64 && coff_files < cab_size {
            return Some((offset, cab_size));
        }
    }
    None
}

fn extract_amds_msi_from_itunes_setup(setup_exe: &Path, output_dir: &Path) -> Result<PathBuf> {
    let mut file = fs::File::open(setup_exe)
        .with_context(|| format!("无法打开安装包 {}", setup_exe.display()))?;
    let total_len = file.metadata()?.len();
    let scan_len = total_len.min(4 * 1024 * 1024) as usize;
    let mut prefix = vec![0u8; scan_len];
    file.read_exact(&mut prefix)?;

    let (cab_offset, cab_size) = find_embedded_cab_offset(&prefix, total_len)
        .context("安装包内未找到可提取的 CAB 驱动归档")?;

    fs::create_dir_all(output_dir)?;
    let cab_path = output_dir.join("apple-driver-payload.cab");
    file.seek(SeekFrom::Start(cab_offset as u64))?;
    let mut limited = file.take(cab_size);
    let mut cab_file = fs::File::create(&cab_path)?;
    io::copy(&mut limited, &mut cab_file)?;
    cab_file.sync_all()?;
    drop(cab_file);

    let msi_path = output_dir.join(AMDS_MSI_NAME);
    if msi_path.exists() {
        let _ = fs::remove_file(&msi_path);
    }

    let expand_status = Command::new(system32_tool("expand.exe"))
        .arg(format!("-F:{AMDS_MSI_NAME}"))
        .arg(&cab_path)
        .arg(output_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("无法调用 Windows 内置 expand.exe 提取驱动 MSI")?;
    let _ = fs::remove_file(&cab_path);

    ensure!(
        expand_status.success() && msi_path.is_file() && msi_path.metadata().is_ok_and(|m| m.len() > 0),
        "未能从安装包中提取出 {AMDS_MSI_NAME}。"
    );
    Ok(msi_path)
}

fn install_amds_from_itunes_setup(setup_exe: &Path, work_dir: &Path) -> Result<()> {
    println!("正在从苹果官方安装包提取纯 USB 驱动组件（{AMDS_MSI_NAME}，不会安装多余的 iTunes 主程序）...");
    match extract_amds_msi_from_itunes_setup(setup_exe, work_dir) {
        Ok(msi_path) => {
            println!("正在安装 Apple Mobile Device Service（如弹出系统 UAC 请点确认）...");
            let status = Command::new(system32_tool("msiexec.exe"))
                .arg("/i")
                .arg(&msi_path)
                .args(["/qb", "/norestart"])
                .status()
                .context("无法启动 Windows Installer (msiexec.exe)")?;
            let code = status.code().unwrap_or(1);
            let _ = fs::remove_file(&msi_path);
            ensure!(
                code == 0 || code == 3010,
                "{AMDS_MSI_NAME} 安装失败（退出码 {code}）。"
            );
            Ok(())
        }
        Err(err) => {
            eprintln!("提取独立驱动 MSI 失败（{err:#}），将改为直接启动完整官方安装程序...");
            let code = run_installer_and_wait(setup_exe, None)?;
            ensure!(
                code == 0 || code == 3010,
                "苹果官方独立安装程序退出码为 {code}。"
            );
            Ok(())
        }
    }
}

fn install_apple_driver_via_winget() -> Result<()> {
    let cache_dir = PathBuf::from(env::var_os("LOCALAPPDATA").context("无法定位 LOCALAPPDATA")?)
        .join("UnityIpaWorkflow")
        .join("Cache")
        .join("AppleDriverWinget");
    if cache_dir.exists() {
        let _ = fs::remove_dir_all(&cache_dir);
    }
    fs::create_dir_all(&cache_dir)?;

    println!("正在通过 winget 下载并校验苹果官方 64 位安装包（无需微软商店）...");
    let status = Command::new("winget.exe")
        .args([
            "download",
            "--id",
            WINGET_APPLE_ITUNES_ID,
            "--source",
            "winget",
            "--accept-package-agreements",
            "--accept-source-agreements",
            "-d",
        ])
        .arg(&cache_dir)
        .status()
        .context("无法启动 winget.exe")?;
    let code = status.code().unwrap_or(1);
    ensure!(
        status.success(),
        "winget 下载苹果官方安装包失败（退出码 {code}）。"
    );

    let setup_exe = fs::read_dir(&cache_dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        })
        .context("winget 下载完成后未找到苹果官方安装程序（.exe）。")?;

    let install_res = install_amds_from_itunes_setup(&setup_exe, &cache_dir);
    if install_res.is_ok() {
        let _ = fs::remove_dir_all(&cache_dir);
    }
    install_res
}

async fn download_and_run_apple_desktop_installer() -> Result<()> {
    let http = crate::github::build_http_client()?;
    let cache_dir = PathBuf::from(env::var_os("LOCALAPPDATA").context("无法定位 LOCALAPPDATA")?)
        .join("UnityIpaWorkflow")
        .join("Cache")
        .join("AppleDriverDirect");
    fs::create_dir_all(&cache_dir)?;
    let installer_path = cache_dir.join("iTunes64Setup.exe");
    let part_path = cache_dir.join("iTunes64Setup.exe.part");

    println!("正在从苹果官网直链下载 64 位独立安装包（无需微软商店）...");
    let mut resp = tokio::time::timeout(Duration::from_secs(60), http.get(APPLE_ITUNES_WIN64_URL).send())
        .await
        .context("连接苹果官方下载服务器超时")?
        .context("请求苹果官方独立安装包失败")?
        .error_for_status()
        .context("苹果官方下载服务器返回错误状态")?;
    ensure!(
        is_allowed_apple_download_url(resp.url().as_str()),
        "拒绝从非苹果官方域名下载安装包（{}）。",
        resp.url()
    );

    let total_bytes = resp.content_length();
    if let Some(total) = total_bytes {
        println!(
            "安装包大小约 {:.1} MB，下载中...",
            total as f64 / (1024.0 * 1024.0)
        );
    }

    let mut file = fs::File::create(&part_path)
        .with_context(|| format!("无法创建临时文件 {}", part_path.display()))?;
    let mut downloaded: u64 = 0;
    let mut next_report: u64 = 25 * 1024 * 1024;
    let download_res: Result<()> = async {
        while let Some(chunk) = tokio::time::timeout(Duration::from_secs(60), resp.chunk())
            .await
            .context("下载苹果官方独立安装包超时")?
            .context("读取苹果官方独立安装包数据失败")?
        {
            file.write_all(&chunk)?;
            downloaded += chunk.len() as u64;
            if downloaded >= next_report {
                match total_bytes {
                    Some(total) if total > 0 => println!(
                        "已下载 {:.1} / {:.1} MB...",
                        downloaded as f64 / (1024.0 * 1024.0),
                        total as f64 / (1024.0 * 1024.0)
                    ),
                    _ => println!("已下载 {:.1} MB...", downloaded as f64 / (1024.0 * 1024.0)),
                }
                next_report += 25 * 1024 * 1024;
            }
        }
        file.sync_all()?;
        Ok(())
    }
    .await;
    drop(file);
    if let Err(err) = download_res {
        let _ = fs::remove_file(&part_path);
        return Err(err);
    }

    if installer_path.exists() {
        let _ = fs::remove_file(&installer_path);
    }
    fs::rename(&part_path, &installer_path)
        .with_context(|| format!("无法保存安装包到 {}", installer_path.display()))?;

    let install_res = install_amds_from_itunes_setup(&installer_path, &cache_dir);
    if install_res.is_ok() {
        let _ = fs::remove_dir_all(&cache_dir);
    }
    install_res
}

/// Opens the Microsoft Store page for Apple Devices (or web fallback).
pub fn open_apple_devices_store() -> Result<()> {
    if open_url(APPLE_DEVICES_STORE_URI).is_ok() {
        return Ok(());
    }
    open_url(APPLE_DEVICES_WEB_URL)
}

fn open_store_with_hint() {
    if let Err(err) = open_apple_devices_store() {
        eprintln!("{err:#}");
        println!("请打开微软商店搜索并安装「Apple Devices」，或访问：{APPLE_DEVICES_WEB_URL}");
    } else {
        println!("已打开 Apple Devices 商店页面，请点击「获取 / 安装」。");
    }
}

/// Checks whether Apple Mobile Device Service / usbmuxd is reachable, guiding the user to install
/// Apple Devices (or falling back to Apple's standalone desktop driver when Store is unavailable).
pub async fn ensure_apple_usb_ready() -> Result<()> {
    if crate::pairing::is_usbmuxd_available().await {
        println!("✅ Apple USB 驱动服务已就绪。");
        return Ok(());
    }

    if try_start_apple_usb_service() && wait_for_usbmuxd(5).await {
        println!("✅ 已启动 Apple USB 驱动服务，设备通信已就绪。");
        return Ok(());
    }

    let store = detect_store_availability();
    let winget_available = has_winget();

    loop {
        if crate::pairing::is_usbmuxd_available().await {
            println!("✅ Apple USB 驱动服务已就绪。");
            return Ok(());
        }

        println!();
        println!("未检测到 Windows 上的 Apple USB 驱动服务（Apple Mobile Device Service）。");
        println!("在 Windows 上给 iPhone 装应用，需要先安装 Apple 官方 USB 驱动服务。");

        if let Some(reason) = store.reason() {
            println!("⚠️ {reason}");
            println!("将优先提取并安装苹果官方纯 USB 驱动组件（AppleMobileDeviceSupport64.msi，无需微软商店、不装多余的 iTunes）：");
            if winget_available {
                println!("  1 · 通过 winget 下载官方包并自动提取安装纯 Apple USB 驱动（推荐，无需微软商店）");
                println!("  2 · 直接从苹果官网下载并自动提取安装纯 Apple USB 驱动（无需 winget 与商店）");
                println!("  3 · 仍尝试打开微软商店「Apple Devices」页面");
                let choice = crate::prompt(
                    "请选择安装方式（直接按 Enter 默认选 1，输入 s 暂时跳过，q 取消）",
                )?;
                match choice.to_ascii_lowercase().as_str() {
                    "" | "1" => {
                        if let Err(err) = install_apple_driver_via_winget() {
                            eprintln!("{err:#}");
                            println!("可改选 2 自动下载苹果官方独立安装包，或访问：{APPLE_ITUNES_WIN64_URL}");
                            continue;
                        }
                        let _ = try_start_apple_usb_service();
                        if wait_for_usbmuxd(8).await {
                            println!("✅ Apple USB 驱动服务已就绪。");
                            return Ok(());
                        }
                    }
                    "2" => {
                        if let Err(err) = download_and_run_apple_desktop_installer().await {
                            eprintln!("{err:#}");
                            println!("正在尝试在浏览器打开官方下载页：{APPLE_ITUNES_WIN64_URL}");
                            let _ = open_url(APPLE_ITUNES_WIN64_URL);
                        } else {
                            let _ = try_start_apple_usb_service();
                            if wait_for_usbmuxd(8).await {
                                println!("✅ Apple USB 驱动服务已就绪。");
                                return Ok(());
                            }
                        }
                    }
                    "3" => open_store_with_hint(),
                    "s" => return Ok(()),
                    "q" => anyhow::bail!("已取消操作。"),
                    _ => {
                        println!("请输入 1、2、3、s 或 q。");
                        continue;
                    }
                }
            } else {
                println!("  1 · 从苹果官网下载并自动提取安装纯 Apple USB 驱动（推荐，无需微软商店）");
                println!("  2 · 在浏览器打开苹果官方独立安装包下载页");
                println!("  3 · 仍尝试打开微软商店「Apple Devices」页面");
                let choice = crate::prompt(
                    "请选择安装方式（直接按 Enter 默认选 1，输入 s 暂时跳过，q 取消）",
                )?;
                match choice.to_ascii_lowercase().as_str() {
                    "" | "1" => {
                        if let Err(err) = download_and_run_apple_desktop_installer().await {
                            eprintln!("{err:#}");
                            println!("正在尝试在浏览器打开官方下载页：{APPLE_ITUNES_WIN64_URL}");
                            let _ = open_url(APPLE_ITUNES_WIN64_URL);
                        } else {
                            let _ = try_start_apple_usb_service();
                            if wait_for_usbmuxd(8).await {
                                println!("✅ Apple USB 驱动服务已就绪。");
                                return Ok(());
                            }
                        }
                    }
                    "2" => {
                        if let Err(err) = open_url(APPLE_ITUNES_WIN64_URL) {
                            eprintln!("{err:#}");
                            println!("请手动在浏览器访问下载并安装：{APPLE_ITUNES_WIN64_URL}");
                        } else {
                            println!(
                                "已打开苹果官方 64 位独立安装包下载页，下载并安装完成后回到此处继续。"
                            );
                        }
                    }
                    "3" => open_store_with_hint(),
                    "s" => return Ok(()),
                    "q" => anyhow::bail!("已取消操作。"),
                    _ => {
                        println!("请输入 1、2、3、s 或 q。");
                        continue;
                    }
                }
            }
        } else {
            println!("  1 · 打开微软商店安装「Apple Devices（Apple 设备）」（推荐）");
            if winget_available {
                println!("  2 · 微软商店打不开？通过 winget 下载并自动提取安装纯 Apple USB 驱动");
                println!("  3 · 直接从苹果官网下载并自动提取安装纯 Apple USB 驱动");
            } else {
                println!(
                    "  2 · 微软商店打不开？从苹果官网下载并自动提取安装纯 Apple USB 驱动"
                );
            }
            let choice = crate::prompt(
                "请选择安装方式（直接按 Enter 默认选 1，输入 s 暂时跳过，q 取消）",
            )?;
            match choice.to_ascii_lowercase().as_str() {
                "" | "1" => open_store_with_hint(),
                "2" if winget_available => {
                    if let Err(err) = install_apple_driver_via_winget() {
                        eprintln!("{err:#}");
                        println!("可改选 3 自动下载官方独立安装包，或访问：{APPLE_ITUNES_WIN64_URL}");
                        continue;
                    }
                    let _ = try_start_apple_usb_service();
                    if wait_for_usbmuxd(8).await {
                        println!("✅ Apple USB 驱动服务已就绪。");
                        return Ok(());
                    }
                }
                "2" if !winget_available => {
                    if let Err(err) = download_and_run_apple_desktop_installer().await {
                        eprintln!("{err:#}");
                        println!("正在尝试在浏览器打开官方下载页：{APPLE_ITUNES_WIN64_URL}");
                        let _ = open_url(APPLE_ITUNES_WIN64_URL);
                    } else {
                        let _ = try_start_apple_usb_service();
                        if wait_for_usbmuxd(8).await {
                            println!("✅ Apple USB 驱动服务已就绪。");
                            return Ok(());
                        }
                    }
                }
                "3" if winget_available => {
                    if let Err(err) = download_and_run_apple_desktop_installer().await {
                        eprintln!("{err:#}");
                        println!("正在尝试在浏览器打开官方下载页：{APPLE_ITUNES_WIN64_URL}");
                        let _ = open_url(APPLE_ITUNES_WIN64_URL);
                    } else {
                        let _ = try_start_apple_usb_service();
                        if wait_for_usbmuxd(8).await {
                            println!("✅ Apple USB 驱动服务已就绪。");
                            return Ok(());
                        }
                    }
                }
                "s" => return Ok(()),
                "q" => anyhow::bail!("已取消操作。"),
                _ => {
                    println!("请输入上方编号、s 或 q。");
                    continue;
                }
            }
        }

        let next = crate::prompt(
            "安装完成后请按 Enter 重新检测（如需换用其他安装方式请输入 r，输入 s 跳过，q 取消）",
        )?;
        match next.to_ascii_lowercase().as_str() {
            "s" => return Ok(()),
            "q" => anyhow::bail!("已取消操作。"),
            "r" => continue,
            _ => {
                let _ = try_start_apple_usb_service();
                if wait_for_usbmuxd(3).await {
                    println!("✅ Apple USB 驱动服务已就绪。");
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_reg_dword_hex_and_decimal() {
        let raw = "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System\r\n    EnableLUA    REG_DWORD    0x0\r\n";
        assert_eq!(parse_reg_dword(raw, "EnableLUA"), Some(0));
        assert_eq!(parse_reg_dword(raw, "enablelua"), Some(0));
        assert_eq!(parse_reg_dword(raw, "FilterAdministratorToken"), None);

        let raw_one = "    FilterAdministratorToken    REG_DWORD    0x1\n";
        assert_eq!(parse_reg_dword(raw_one, "FilterAdministratorToken"), Some(1));
    }

    #[test]
    fn detects_builtin_administrator_sid() {
        let admin_csv =
            "\"win-ck27ci02ev5\\administrator\",\"S-1-5-21-4169531704-527098007-4034291378-500\"\r\n";
        assert!(is_builtin_admin_sid(admin_csv));

        let regular_csv =
            "\"pc\\alice\",\"S-1-5-21-4169531704-527098007-4034291378-1001\"\r\n";
        assert!(!is_builtin_admin_sid(regular_csv));

        let tricky = "\"pc\\user-500\",\"S-1-5-21-123-456-1002\"";
        assert!(!is_builtin_admin_sid(tricky));
    }

    #[test]
    fn evaluates_store_availability_rules() {
        assert_eq!(
            evaluate_store_availability(Some(0), Some(1), true, false, true),
            StoreAvailability::UacDisabled
        );
        assert_eq!(
            evaluate_store_availability(Some(1), Some(1), false, true, true),
            StoreAvailability::PolicyDisabled
        );
        assert_eq!(
            evaluate_store_availability(Some(1), Some(0), true, false, true),
            StoreAvailability::BuiltinAdminBlocked
        );
        assert_eq!(
            evaluate_store_availability(Some(1), None, true, false, true),
            StoreAvailability::BuiltinAdminBlocked
        );
        assert_eq!(
            evaluate_store_availability(Some(1), Some(1), true, false, false),
            StoreAvailability::StoreNotRegistered
        );
        assert_eq!(
            evaluate_store_availability(Some(1), Some(1), true, false, true),
            StoreAvailability::Available
        );
        assert_eq!(
            evaluate_store_availability(Some(1), Some(0), false, false, true),
            StoreAvailability::Available
        );
    }

    #[test]
    fn validates_apple_download_urls() {
        assert!(is_allowed_apple_download_url(
            "https://www.apple.com/itunes/download/win64"
        ));
        assert!(is_allowed_apple_download_url(
            "https://secure-appldnld.apple.com/itunes12/142-28289/iTunes64Setup.exe"
        ));
        assert!(is_allowed_apple_download_url(
            "https://updates.cdn-apple.com/example/iTunes64Setup.exe"
        ));
        assert!(!is_allowed_apple_download_url(
            "http://www.apple.com/itunes/download/win64"
        ));
        assert!(!is_allowed_apple_download_url(
            "https://evil-apple.com/iTunes64Setup.exe"
        ));
        assert!(!is_allowed_apple_download_url(
            "https://apple.com.evil.example/iTunes64Setup.exe"
        ));
    }

    #[test]
    fn finds_embedded_cab_header_with_validation() {
        let mut fake_exe = vec![0x90u8; 128];
        // False positive MSCF with non-zero reserved bytes must be ignored.
        fake_exe[16..20].copy_from_slice(b"MSCF");
        fake_exe[20] = 1;

        // Valid CAB header starting at offset 64.
        let cab_offset = 64;
        let cab_size: u32 = 4096;
        let coff_files: u32 = 44;
        fake_exe[cab_offset..cab_offset + 4].copy_from_slice(b"MSCF");
        fake_exe[cab_offset + 4..cab_offset + 8].copy_from_slice(&0u32.to_le_bytes());
        fake_exe[cab_offset + 8..cab_offset + 12].copy_from_slice(&cab_size.to_le_bytes());
        fake_exe[cab_offset + 12..cab_offset + 16].copy_from_slice(&0u32.to_le_bytes());
        fake_exe[cab_offset + 16..cab_offset + 20].copy_from_slice(&coff_files.to_le_bytes());
        fake_exe[cab_offset + 20..cab_offset + 24].copy_from_slice(&0u32.to_le_bytes());
        fake_exe[cab_offset + 24] = 3;
        fake_exe[cab_offset + 25] = 1;

        assert_eq!(
            find_embedded_cab_offset(&fake_exe, (cab_offset as u64) + (cab_size as u64)),
            Some((cab_offset, cab_size as u64))
        );
        // Truncated total_file_len must be rejected.
        assert_eq!(
            find_embedded_cab_offset(&fake_exe, (cab_offset as u64) + 512),
            None
        );
    }
}

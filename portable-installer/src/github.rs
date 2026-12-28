use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64_STANDARD};
use reqwest::{
    StatusCode,
    header::{
        ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, LOCATION, RANGE, USER_AGENT,
    },
    redirect::Policy,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    env,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;
use zip::ZipArchive;

const WORKFLOW_FILE_NAME: &str = "unity-ios-from-xcode.yml";
const WORKFLOW_YML: &str = include_str!("../../workflows/unity-ios-from-xcode.yml");
const BUILTIN_GITHUB_CLIENT_ID: Option<&str> = option_env!("UNITY_IOS_GITHUB_CLIENT_ID");
const DEFAULT_GITHUB_CLIENT_ID: &str = "Ov23liqKffZYnsbi99e8";

const GITHUB_API_BASE: &str = "https://api.github.com";
const GITHUB_DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
const GITHUB_ACCESS_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const GITHUB_OAUTH_APPS_URL: &str = "https://github.com/settings/developers";

const UPLOAD_CHUNK_BYTES: usize = 8 * 1024 * 1024;
const DOWNLOAD_CHUNK_BYTES: u64 = 4 * 1024 * 1024;
const UPLOAD_PART_MAX_ATTEMPTS: usize = 5;
const UPLOAD_PART_TIMEOUT_SECS: u64 = 120;
const DOWNLOAD_MAX_ATTEMPTS: usize = 8;

pub struct GitHubAuth {
    pub login: String,
    pub token: Zeroizing<String>,
}

#[derive(Deserialize)]
struct DeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    #[serde(default = "default_poll_interval")]
    interval: u64,
}

fn default_poll_interval() -> u64 {
    5
}

#[derive(Deserialize)]
struct AccessTokenResponse {
    access_token: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

#[derive(Deserialize)]
struct UserResponse {
    login: String,
}

#[derive(Deserialize)]
struct RepoResponse {
    private: bool,
    default_branch: String,
}

#[derive(Deserialize)]
struct ContentResponse {
    content: String,
    sha: String,
}

#[derive(Deserialize)]
struct ReleaseResponse {
    id: u64,
    upload_url: String,
}

#[derive(Deserialize)]
struct ReleaseAssetSummary {
    id: u64,
    name: String,
    #[serde(default)]
    size: u64,
}

#[derive(Deserialize)]
struct DispatchResponse {
    workflow_run_id: Option<u64>,
    html_url: Option<String>,
}

#[derive(Deserialize)]
struct RunsListResponse {
    workflow_runs: Vec<WorkflowRunSummary>,
}

#[derive(Deserialize)]
struct WorkflowRunSummary {
    id: u64,
    status: String,
    conclusion: Option<String>,
    html_url: String,
    head_branch: Option<String>,
}

#[derive(Deserialize)]
struct ArtifactsListResponse {
    artifacts: Vec<ArtifactSummary>,
}

#[derive(Deserialize)]
struct ArtifactSummary {
    name: String,
    archive_download_url: String,
    expired: bool,
}

pub fn build_http_client() -> Result<reqwest::Client> {
    let ua = format!("Unity-IPA-Installer/{}", env!("CARGO_PKG_VERSION"));
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_str(&ua)?);
    reqwest::Client::builder()
        .default_headers(headers)
        .connect_timeout(Duration::from_secs(20))
        .build()
        .context("无法初始化 HTTPS 客户端")
}

fn build_transfer_http_client() -> Result<reqwest::Client> {
    let ua = format!("Unity-IPA-Installer/{}", env!("CARGO_PKG_VERSION"));
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_str(&ua)?);
    reqwest::Client::builder()
        .default_headers(headers)
        .http1_only()
        .connect_timeout(Duration::from_secs(20))
        .build()
        .context("无法初始化大文件传输客户端")
}

fn auth_dir() -> Result<PathBuf> {
    Ok(
        PathBuf::from(env::var_os("LOCALAPPDATA").context("无法定位 LOCALAPPDATA")?)
            .join("UnityIpaWorkflow")
            .join("Auth"),
    )
}

fn token_path() -> Result<PathBuf> {
    Ok(auth_dir()?.join("github-token.dpapi"))
}

fn client_id_path() -> Result<PathBuf> {
    Ok(auth_dir()?.join("github-client-id.txt"))
}

pub fn has_saved_token() -> bool {
    token_path().is_ok_and(|p| p.is_file())
}

fn load_saved_token() -> Option<Zeroizing<String>> {
    let path = token_path().ok()?;
    let encrypted = fs::read(path).ok()?;
    let bytes = crate::pairing::crypt(&encrypted, false).ok()?;
    let text = String::from_utf8(bytes.to_vec()).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| Zeroizing::new(trimmed.to_owned()))
}

fn save_token(token: &str) -> Result<()> {
    let path = token_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let encrypted = crate::pairing::crypt(token.as_bytes(), true)?;
    fs::write(path, encrypted)?;
    Ok(())
}

pub fn logout() -> Result<()> {
    let path = token_path()?;
    if path.is_file() {
        fs::remove_file(&path)?;
        println!("已清除本机保存的 GitHub 登录凭据。");
    } else {
        println!("本机未保存 GitHub 登录凭据。");
    }
    Ok(())
}

fn resolve_client_id() -> Result<String> {
    if let Ok(val) = env::var("UNITY_IOS_GITHUB_CLIENT_ID") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    if let Some(val) = BUILTIN_GITHUB_CLIENT_ID.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(val.to_owned());
    }
    if let Ok(path) = client_id_path() {
        if let Ok(saved) = fs::read_to_string(&path) {
            let trimmed = saved.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
        }
    }
    let default_id = DEFAULT_GITHUB_CLIENT_ID.trim();
    if !default_id.is_empty() {
        return Ok(default_id.to_owned());
    }

    println!();
    println!("首次使用未内置 OAuth Client ID 的开发版，需要填写一次 GitHub OAuth App Client ID：");
    println!("  1. 打开 {GITHUB_OAUTH_APPS_URL} → New OAuth App");
    println!("  2. Homepage/Callback 填 http://localhost 即可");
    println!("  3. 在创建页面勾选「Enable Device Flow」，复制 Client ID（无需 Client Secret）");
    if crate::prompt("按 Enter 自动打开 GitHub OAuth 设置页，或输入 s 直接粘贴 Client ID")?
        .eq_ignore_ascii_case("")
    {
        let _ = crate::winui::open_url(GITHUB_OAUTH_APPS_URL);
    }
    let id = crate::prompt("请粘贴 GitHub OAuth Client ID")?;
    ensure!(
        !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')),
        "GitHub Client ID 格式无效。"
    );
    let path = client_id_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, &id)?;
    Ok(id)
}

/// Ensures we have a valid GitHub token with `repo` and `workflow` scopes, running OAuth Device Flow if needed.
pub async fn ensure_github_auth(http: &reqwest::Client) -> Result<GitHubAuth> {
    if let Some(saved) = load_saved_token() {
        match verify_token(http, &saved).await {
            Ok(Some(login)) => {
                println!("✅ 已登录 GitHub 账号：{login}");
                return Ok(GitHubAuth {
                    login,
                    token: saved,
                });
            }
            Ok(None) => {
                println!("本机 GitHub 登录已过期或权限不足，需要重新授权。");
            }
            Err(err) => {
                eprintln!("检查本机 GitHub 登录状态失败：{err:#}");
            }
        }
    }

    let client_id = resolve_client_id()?;
    println!("正在向 GitHub 请求设备登录授权码...");
    let code_resp: DeviceCodeResponse = http
        .post(GITHUB_DEVICE_CODE_URL)
        .header(ACCEPT, "application/json")
        .json(&json!({
            "client_id": client_id,
            "scope": "repo workflow"
        }))
        .send()
        .await
        .context("无法连接 GitHub 登录服务")?
        .error_for_status()
        .context("GitHub 设备授权初始化失败，请检查 OAuth Client ID 是否启用了 Device Flow")?
        .json()
        .await
        .context("无法解析 GitHub 设备授权响应")?;

    println!();
    println!("请在浏览器中完成 GitHub 授权：");
    println!("  网址：{}", code_resp.verification_uri);
    println!("  验证码：{}", code_resp.user_code);
    if let Err(err) = crate::winui::open_url(&code_resp.verification_uri) {
        eprintln!("{err:#}");
    } else {
        println!("已自动为您打开授权页面，输入上方验证码并确认即可。");
    }

    let mut poll_secs = code_resp.interval.max(5);
    let deadline = Instant::now() + Duration::from_secs(code_resp.expires_in.max(60));
    let token = loop {
        ensure!(Instant::now() < deadline, "GitHub 授权超时，请重试。");
        tokio::time::sleep(Duration::from_secs(poll_secs)).await;

        let token_resp: AccessTokenResponse = http
            .post(GITHUB_ACCESS_TOKEN_URL)
            .header(ACCEPT, "application/json")
            .json(&json!({
                "client_id": client_id,
                "device_code": code_resp.device_code,
                "grant_type": "urn:ietf:params:oauth:grant-type:device_code"
            }))
            .send()
            .await
            .context("轮询 GitHub 授权状态失败")?
            .json()
            .await
            .context("解析 GitHub 令牌响应失败")?;

        if let Some(access_token) = token_resp.access_token {
            break Zeroizing::new(access_token);
        }
        match token_resp.error.as_deref() {
            Some("authorization_pending") => continue,
            Some("slow_down") => {
                poll_secs += 5;
                continue;
            }
            Some("access_denied") => bail!("您已取消 GitHub 授权。"),
            Some("expired_token") => bail!("GitHub 设备验证码已过期，请重试。"),
            Some(other) => {
                let desc = token_resp.error_description.as_deref().unwrap_or("");
                bail!("GitHub 授权失败（{other} {desc}）。");
            }
            None => bail!("GitHub 返回了无效的授权响应。"),
        }
    };

    let login = verify_token(http, &token)
        .await?
        .context("已取得令牌但权限验证失败，请确认授权页面勾选了 repo 与 workflow 权限。")?;
    if let Err(err) = save_token(&token) {
        eprintln!("警告：未能将 GitHub 登录状态保存到本机凭据文件：{err:#}");
    }
    println!("✅ GitHub 授权成功：{login}");
    Ok(GitHubAuth { login, token })
}

async fn verify_token(http: &reqwest::Client, token: &str) -> Result<Option<String>> {
    let resp = github_get(http, token, &format!("{GITHUB_API_BASE}/user"))
        .send()
        .await
        .context("无法连接 GitHub API")?;
    if resp.status() == StatusCode::UNAUTHORIZED {
        return Ok(None);
    }
    if !resp.status().is_success() {
        bail!("GitHub 用户信息查询失败（HTTP {}）。", resp.status());
    }
    let scopes = resp
        .headers()
        .get("x-oauth-scopes")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !has_required_scopes(scopes) {
        return Ok(None);
    }
    let user: UserResponse = resp.json().await.context("无法解析 GitHub 用户响应")?;
    Ok(Some(user.login))
}

pub fn has_required_scopes(scopes_header: &str) -> bool {
    let list: Vec<&str> = scopes_header
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    list.iter().any(|s| *s == "repo") && list.iter().any(|s| *s == "workflow")
}

/// Uploads the Xcode archive to a private GitHub repository, triggers the macOS Actions build, and downloads + verifies the unsigned IPA.
pub async fn run_cloud_ipa_build(
    http: &reqwest::Client,
    auth: &GitHubAuth,
    export: &crate::unity::ExportArtifact,
    repo_override: Option<&str>,
) -> Result<PathBuf> {
    let repo_slug = repo_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}/unity-ios-builds", auth.login));
    ensure!(
        validate_repo_slug(&repo_slug),
        "GitHub 仓库格式必须为 owner/repo。"
    );

    let confirm = crate::prompt(&format!(
        "将 Xcode 工程上传到 GitHub 私有仓库 {repo_slug} 并启动 macOS 云端编译。按 Enter 继续，输入其他字符取消"
    ))?;
    ensure!(confirm.is_empty(), "已取消云端编译。");

    let (owner, repo_name) = repo_slug.split_once('/').context("仓库格式无效")?;
    let repo_url = format!("{GITHUB_API_BASE}/repos/{repo_slug}");
    let repo_info: RepoResponse = match github_get(http, &auth.token, &repo_url).send().await? {
        resp if resp.status() == StatusCode::NOT_FOUND => {
            ensure!(
                owner.eq_ignore_ascii_case(&auth.login),
                "找不到目标仓库 {repo_slug}，或当前 GitHub 账号没有创建权限。"
            );
            println!("正在创建私有构建仓库 {repo_slug}...");
            github_post(http, &auth.token, &format!("{GITHUB_API_BASE}/user/repos"))
                .json(&json!({
                    "name": repo_name,
                    "private": true,
                    "auto_init": true
                }))
                .send()
                .await
                .context("创建 GitHub 私有仓库失败")?
                .error_for_status()
                .context("GitHub 拒绝创建私有仓库")?
                .json()
                .await
                .context("解析新建仓库响应失败")?
        }
        resp if resp.status().is_success() => resp.json().await?,
        resp => bail!("读取 GitHub 仓库 {repo_slug} 失败（HTTP {}）。", resp.status()),
    };
    ensure!(
        repo_info.private,
        "安全限制：只能使用私有仓库（Private Repository）存放 Xcode 工程导出物。"
    );

    sync_workflow_file(http, &auth.token, &repo_slug, &repo_info.default_branch, false).await?;

    println!("正在创建私有构建 Release 并上传 Xcode 归档...");
    let release_resp: ReleaseResponse = github_post(
        http,
        &auth.token,
        &format!("{GITHUB_API_BASE}/repos/{repo_slug}/releases"),
    )
    .json(&json!({
        "tag_name": export.tag,
        "target_commitish": repo_info.default_branch,
        "name": export.tag,
        "prerelease": true,
        "body": "Private Unity Xcode export for an iPhone test build."
    }))
    .send()
    .await
    .context("创建 GitHub Release 失败")?
    .error_for_status()
    .context("GitHub 拒绝创建 Release")?
    .json()
    .await
    .context("解析 GitHub Release 响应失败")?;

    let upload_base = strip_upload_url_template(&release_resp.upload_url);
    upload_archive_to_release(
        http,
        &auth.token,
        &repo_slug,
        release_resp.id,
        upload_base,
        &export.archive_path,
    )
    .await?;

    dispatch_and_download_ipa(
        http,
        &auth.token,
        &repo_slug,
        &repo_info.default_branch,
        release_resp.id,
        &export.tag,
        &export.sha256,
        &export.work_dir,
    )
    .await
}

/// Re-triggers macOS cloud compilation against an already-uploaded private Release (skipping archive upload).
pub async fn run_cloud_ipa_build_from_existing_release(
    http: &reqwest::Client,
    auth: &GitHubAuth,
    repo_override: Option<&str>,
    release_tag: &str,
    archive_sha256: &str,
    work_dir: &Path,
    auto_confirm: bool,
) -> Result<PathBuf> {
    let repo_slug = repo_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}/unity-ios-builds", auth.login));
    ensure!(
        validate_repo_slug(&repo_slug),
        "GitHub 仓库格式必须为 owner/repo。"
    );
    ensure!(
        !release_tag.is_empty()
            && release_tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
        "Release 标签格式无效：{release_tag}"
    );

    if !auto_confirm {
        let confirm = crate::prompt(&format!(
            "复用 GitHub 私有仓库 {repo_slug} 中已上传的 Release（{release_tag}）重新触发 macOS 编译。按 Enter 继续，输入其他字符取消"
        ))?;
        ensure!(confirm.is_empty(), "已取消云端编译。");
    }

    let repo_url = format!("{GITHUB_API_BASE}/repos/{repo_slug}");
    let repo_info: RepoResponse = github_get(http, &auth.token, &repo_url)
        .send()
        .await
        .context("读取 GitHub 仓库失败")?
        .error_for_status()
        .with_context(|| format!("找不到或无法访问仓库 {repo_slug}"))?
        .json()
        .await?;
    ensure!(
        repo_info.private,
        "安全限制：只能使用私有仓库（Private Repository）存放 Xcode 工程导出物。"
    );

    sync_workflow_file(
        http,
        &auth.token,
        &repo_slug,
        &repo_info.default_branch,
        auto_confirm,
    )
    .await?;

    let release_url = format!(
        "{GITHUB_API_BASE}/repos/{repo_slug}/releases/tags/{}",
        urlencoding::encode(release_tag)
    );
    let release_resp: ReleaseResponse = github_get(http, &auth.token, &release_url)
        .send()
        .await
        .context("查询已有 GitHub Release 失败")?
        .error_for_status()
        .with_context(|| format!("在仓库 {repo_slug} 中找不到 Release：{release_tag}"))?
        .json()
        .await
        .context("解析已有 GitHub Release 响应失败")?;

    println!("✅ 已复用现有私有 Release：{release_tag}（跳过重新上传归档）");
    dispatch_and_download_ipa(
        http,
        &auth.token,
        &repo_slug,
        &repo_info.default_branch,
        release_resp.id,
        release_tag,
        archive_sha256,
        work_dir,
    )
    .await
}

/// Downloads and SHA-256-verifies `unity-ios-unsigned.ipa` directly from an already-built private Release.
pub async fn download_ipa_from_release_tag(
    http: &reqwest::Client,
    auth: &GitHubAuth,
    repo_override: Option<&str>,
    release_tag: &str,
    work_dir: &Path,
) -> Result<PathBuf> {
    let repo_slug = repo_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}/unity-ios-builds", auth.login));
    ensure!(
        validate_repo_slug(&repo_slug),
        "GitHub 仓库格式必须为 owner/repo。"
    );
    let release_url = format!(
        "{GITHUB_API_BASE}/repos/{repo_slug}/releases/tags/{}",
        urlencoding::encode(release_tag)
    );
    let release_resp: ReleaseResponse = github_get(http, &auth.token, &release_url)
        .send()
        .await
        .context("查询已有 GitHub Release 失败")?
        .error_for_status()
        .with_context(|| format!("在仓库 {repo_slug} 中找不到 Release：{release_tag}"))?
        .json()
        .await
        .context("解析已有 GitHub Release 响应失败")?;

    let ipa_dir = work_dir.join("IPA");
    fs::create_dir_all(&ipa_dir)?;
    let ipa_path = ipa_dir.join("unity-ios-unsigned.ipa");
    let sha_path = ipa_dir.join("unity-ios-unsigned.ipa.sha256");

    let assets = list_release_assets(http, &auth.token, &repo_slug, release_resp.id).await?;
    let ipa_asset = assets
        .iter()
        .find(|a| a.name == "unity-ios-unsigned.ipa")
        .with_context(|| format!("Release {release_tag} 中未找到 unity-ios-unsigned.ipa 附件。"))?;
    let sha_asset = assets
        .iter()
        .find(|a| a.name == "unity-ios-unsigned.ipa.sha256")
        .with_context(|| {
            format!("Release {release_tag} 中未找到 unity-ios-unsigned.ipa.sha256 附件。")
        })?;

    download_release_asset_to_file(&auth.token, &repo_slug, sha_asset, &sha_path).await?;
    download_release_asset_to_file(&auth.token, &repo_slug, ipa_asset, &ipa_path).await?;

    let manifest = fs::read_to_string(&sha_path)?;
    let actual_sha = crate::unity::sha256_file(&ipa_path)?;
    ensure!(
        verify_sha256_manifest(&manifest, &actual_sha),
        "下载的 IPA 未通过 SHA-256 校验。"
    );

    println!("✅ IPA 已下载并通过校验：{}", ipa_path.display());
    Ok(ipa_path)
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_and_download_ipa(
    http: &reqwest::Client,
    token: &str,
    repo_slug: &str,
    default_branch: &str,
    release_id: u64,
    release_tag: &str,
    archive_sha256: &str,
    work_dir: &Path,
) -> Result<PathBuf> {
    println!("正在触发 GitHub Actions macOS 云端编译...");
    let prev_ids = fetch_recent_run_ids(http, token, repo_slug).await.unwrap_or_default();
    let mut dispatch_resp = build_workflow_dispatch_request(
        http,
        token,
        repo_slug,
        default_branch,
        release_tag,
        archive_sha256,
        true,
    )
    .send()
    .await
    .context("触发 GitHub Actions 工作流失败")?;
    if matches!(
        dispatch_resp.status(),
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
    ) {
        dispatch_resp = build_workflow_dispatch_request(
            http,
            token,
            repo_slug,
            default_branch,
            release_tag,
            archive_sha256,
            false,
        )
        .send()
        .await
        .context("触发 GitHub Actions 工作流失败")?;
    }
    if !dispatch_resp.status().is_success() {
        let status = dispatch_resp.status();
        let body = dispatch_resp.text().await.unwrap_or_default();
        let detail: String = body.trim().chars().take(512).collect();
        if detail.is_empty() {
            bail!("GitHub Actions 触发失败（HTTP {status}）。请检查仓库 Actions 是否已启用。");
        }
        bail!("GitHub Actions 触发失败（HTTP {status}）：{detail}");
    }

    let mut run_id = None;
    let mut html_url = format!("https://github.com/{repo_slug}/actions");
    if dispatch_resp.status() == StatusCode::OK {
        if let Ok(parsed) = dispatch_resp.json::<DispatchResponse>().await {
            run_id = parsed.workflow_run_id;
            if let Some(url) = parsed.html_url {
                html_url = url;
            }
        }
    }

    let run_id = match run_id {
        Some(id) => id,
        None => {
            let mut found = None;
            for _ in 0..15 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if let Ok(runs) = fetch_recent_runs(http, token, repo_slug).await {
                    if let Some(run) = runs.into_iter().find(|r| {
                        !prev_ids.contains(&r.id)
                            && r.head_branch.as_deref() == Some(default_branch)
                    }) {
                        html_url = run.html_url;
                        found = Some(run.id);
                        break;
                    }
                }
            }
            found.with_context(|| {
                format!("已触发构建但未能获取运行编号，请打开查看：{html_url}")
            })?
        }
    };

    println!("云端编译已启动：{html_url}");
    let start = Instant::now();
    let mut last_status = String::new();
    loop {
        let run: WorkflowRunSummary = github_get(
            http,
            token,
            &format!("{GITHUB_API_BASE}/repos/{repo_slug}/actions/runs/{run_id}"),
        )
        .send()
        .await
        .context("查询 GitHub Actions 编译状态失败")?
        .error_for_status()
        .context("查询 GitHub Actions 运行详情返回错误")?
        .json()
        .await?;

        if run.status != last_status {
            let elapsed = start.elapsed().as_secs();
            println!(
                "  [{}m{:02}s] 编译状态：{}",
                elapsed / 60,
                elapsed % 60,
                translate_run_status(&run.status)
            );
            last_status = run.status.clone();
        }
        if run.status == "completed" {
            ensure!(
                run.conclusion.as_deref() == Some("success"),
                "云端编译失败（结论：{}）。请打开日志页面查看详情：{}",
                run.conclusion.as_deref().unwrap_or("unknown"),
                run.html_url
            );
            break;
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }

    download_and_verify_ipa(http, token, repo_slug, release_id, run_id, work_dir).await
}

async fn sync_workflow_file(
    http: &reqwest::Client,
    token: &str,
    repo_slug: &str,
    default_branch: &str,
    auto_confirm: bool,
) -> Result<()> {
    let contents_url =
        format!("{GITHUB_API_BASE}/repos/{repo_slug}/contents/.github/workflows/{WORKFLOW_FILE_NAME}");
    let existing = github_get(http, token, &contents_url).send().await?;
    let encoded_local = BASE64_STANDARD.encode(WORKFLOW_YML.as_bytes());

    if existing.status() == StatusCode::OK {
        let remote: ContentResponse = existing.json().await?;
        let cleaned_b64: String = remote.content.chars().filter(|c| !c.is_whitespace()).collect();
        let remote_bytes = BASE64_STANDARD
            .decode(&cleaned_b64)
            .context("无法解码仓库中现有的工作流文件")?;
        let remote_text = String::from_utf8_lossy(&remote_bytes);
        if !normalize_newlines_equal(&remote_text, WORKFLOW_YML) {
            if !auto_confirm {
                let answer = crate::prompt(
                    "私有仓库中存在旧版/不同版本的构建工作流，按 Enter 自动更新为最新版，输入其他字符取消",
                )?;
                ensure!(answer.is_empty(), "已取消操作。");
            } else {
                println!("正在自动更新私有仓库中的构建工作流为最新版...");
            }
            github_put(http, token, &contents_url)
                .json(&json!({
                    "message": "Update Unity iOS build workflow",
                    "content": encoded_local,
                    "sha": remote.sha,
                    "branch": default_branch
                }))
                .send()
                .await?
                .error_for_status()
                .context("更新 GitHub 工作流文件失败")?;
        }
    } else if existing.status() == StatusCode::NOT_FOUND {
        println!("正在向私有仓库写入 iOS 编译工作流...");
        github_put(http, token, &contents_url)
            .json(&json!({
                "message": "Add Unity iOS build workflow",
                "content": encoded_local,
                "branch": default_branch
            }))
            .send()
            .await?
            .error_for_status()
            .context("写入 GitHub 工作流文件失败（请确认授权包含 workflow 权限）")?;
    } else {
        bail!("读取仓库工作流配置失败（HTTP {}）。", existing.status());
    }

    let workflow_api = format!(
        "{GITHUB_API_BASE}/repos/{repo_slug}/actions/workflows/{WORKFLOW_FILE_NAME}"
    );
    for attempt in 0..5 {
        let resp = github_get(http, token, &workflow_api).send().await?;
        if resp.status().is_success() {
            return Ok(());
        }
        if attempt == 4 {
            bail!(
                "GitHub 尚未启用该工作流，请打开 https://github.com/{repo_slug}/actions 检查一次后重试。"
            );
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Ok(())
}

async fn fetch_recent_runs(
    http: &reqwest::Client,
    token: &str,
    repo_slug: &str,
) -> Result<Vec<WorkflowRunSummary>> {
    let url = format!(
        "{GITHUB_API_BASE}/repos/{repo_slug}/actions/workflows/{WORKFLOW_FILE_NAME}/runs?event=workflow_dispatch&per_page=10"
    );
    let resp: RunsListResponse = github_get(http, token, &url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(resp.workflow_runs)
}

async fn fetch_recent_run_ids(
    http: &reqwest::Client,
    token: &str,
    repo_slug: &str,
) -> Result<Vec<u64>> {
    Ok(fetch_recent_runs(http, token, repo_slug)
        .await?
        .into_iter()
        .map(|r| r.id)
        .collect())
}

async fn upload_archive_to_release(
    http: &reqwest::Client,
    token: &str,
    repo_slug: &str,
    release_id: u64,
    upload_base: &str,
    archive_path: &Path,
) -> Result<()> {
    let mut file = File::open(archive_path)
        .with_context(|| format!("无法读取归档 {}", archive_path.display()))?;
    let total_bytes = file.metadata()?.len();
    ensure!(total_bytes > 0, "Xcode 归档文件为空，无法上传。");

    let total_parts = archive_part_count(total_bytes, UPLOAD_CHUNK_BYTES);
    let transfer_http = build_transfer_http_client()?;

    if total_parts == 1 {
        println!(
            "正在上传 {:.1} MB Xcode 工程压缩包（HTTP/1.1，支持自动重试）...",
            total_bytes as f64 / (1024.0 * 1024.0)
        );
    } else {
        println!(
            "归档大小 {:.1} MB，将拆分为 {total_parts} 个分片（每片 {:.0} MB，HTTP/1.1 独立上传并支持自动重试）...",
            total_bytes as f64 / (1024.0 * 1024.0),
            UPLOAD_CHUNK_BYTES as f64 / (1024.0 * 1024.0)
        );
    }

    let mut uploaded_bytes: u64 = 0;
    let mut chunk_buf = Vec::with_capacity(UPLOAD_CHUNK_BYTES.min(total_bytes as usize));
    for part_index in 0..total_parts {
        let remaining = total_bytes - uploaded_bytes;
        let expected_len = (remaining as usize).min(UPLOAD_CHUNK_BYTES);
        chunk_buf.resize(expected_len, 0);
        file.read_exact(&mut chunk_buf)
            .with_context(|| format!("读取第 {} 片归档数据失败", part_index + 1))?;

        let asset_name = archive_asset_name(part_index, total_parts);
        let content_type = if total_parts == 1 {
            "application/gzip"
        } else {
            "application/octet-stream"
        };
        let upload_url = format!("{upload_base}?name={asset_name}");

        let part_start = Instant::now();
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 1..=UPLOAD_PART_MAX_ATTEMPTS {
            if attempt > 1 {
                let _ = delete_release_asset_by_name(http, token, repo_slug, release_id, &asset_name)
                    .await;
            }
            let send_res = github_post(&transfer_http, token, &upload_url)
                .header(CONTENT_TYPE, content_type)
                .timeout(Duration::from_secs(UPLOAD_PART_TIMEOUT_SECS))
                .body(chunk_buf.clone())
                .send()
                .await;

            match send_res {
                Ok(resp) if resp.status().is_success() => {
                    last_err = None;
                    break;
                }
                Ok(resp) => {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    let snippet: String = body.trim().chars().take(200).collect();
                    let err = if snippet.is_empty() {
                        anyhow::anyhow!("HTTP {status}")
                    } else {
                        anyhow::anyhow!("HTTP {status}: {snippet}")
                    };
                    let retryable = status == StatusCode::UNPROCESSABLE_ENTITY
                        || status == StatusCode::TOO_MANY_REQUESTS
                        || status == StatusCode::REQUEST_TIMEOUT
                        || status.is_server_error();
                    if !retryable {
                        return Err(err).context("GitHub 拒绝接收 Xcode 归档附件");
                    }
                    last_err = Some(err);
                }
                Err(err) => {
                    last_err = Some(anyhow::Error::new(err));
                }
            }

            if attempt < UPLOAD_PART_MAX_ATTEMPTS {
                let wait_secs = (attempt * 2) as u64;
                eprintln!(
                    "  ⚠️ 分片 {}/{total_parts} 上传受阻（第 {attempt}/{UPLOAD_PART_MAX_ATTEMPTS} 次）：{}，{wait_secs} 秒后自动重试...",
                    part_index + 1,
                    last_err.as_ref().map(|e| format!("{e:#}")).unwrap_or_default()
                );
                tokio::time::sleep(Duration::from_secs(wait_secs)).await;
            }
        }

        if let Some(err) = last_err {
            return Err(err).with_context(|| {
                format!(
                    "上传第 {}/{total_parts} 片归档（{asset_name}）到 GitHub 失败。已导出的本地归档仍保留在 {}，可直接选菜单 4 续传。",
                    part_index + 1,
                    archive_path.display()
                )
            });
        }

        uploaded_bytes += expected_len as u64;
        let elapsed_secs = part_start.elapsed().as_secs_f64().max(0.001);
        let speed_kbs = (expected_len as f64 / 1024.0) / elapsed_secs;
        let pct = (uploaded_bytes as f64 / total_bytes as f64) * 100.0;
        println!(
            "  [{}/{total_parts}] 已上传 {:.1} / {:.1} MB ({pct:.1}%) · 本片耗时 {:.1}s（{speed_kbs:.0} KB/s）",
            part_index + 1,
            uploaded_bytes as f64 / (1024.0 * 1024.0),
            total_bytes as f64 / (1024.0 * 1024.0),
            elapsed_secs
        );
    }

    println!("✅ Xcode 归档已全部上传完成。");
    Ok(())
}

async fn list_release_assets(
    http: &reqwest::Client,
    token: &str,
    repo_slug: &str,
    release_id: u64,
) -> Result<Vec<ReleaseAssetSummary>> {
    let mut all = Vec::new();
    for page in 1..=20 {
        let list_url = format!(
            "{GITHUB_API_BASE}/repos/{repo_slug}/releases/{release_id}/assets?per_page=100&page={page}"
        );
        let resp = github_get(http, token, &list_url).send().await?;
        if !resp.status().is_success() {
            break;
        }
        let assets: Vec<ReleaseAssetSummary> = resp.json().await?;
        let count = assets.len();
        all.extend(assets);
        if count < 100 {
            break;
        }
    }
    Ok(all)
}

async fn delete_release_asset_by_name(
    http: &reqwest::Client,
    token: &str,
    repo_slug: &str,
    release_id: u64,
    asset_name: &str,
) -> Result<()> {
    for asset in list_release_assets(http, token, repo_slug, release_id).await? {
        if asset.name == asset_name {
            let del_url =
                format!("{GITHUB_API_BASE}/repos/{repo_slug}/releases/assets/{}", asset.id);
            let _ = http
                .delete(&del_url)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header(ACCEPT, "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .send()
                .await;
        }
    }
    Ok(())
}

async fn download_and_verify_ipa(
    http: &reqwest::Client,
    token: &str,
    repo_slug: &str,
    release_id: u64,
    run_id: u64,
    work_dir: &Path,
) -> Result<PathBuf> {
    println!("云端编译成功！正在下载并校验 IPA 产物...");
    let ipa_dir = work_dir.join("IPA");
    fs::create_dir_all(&ipa_dir)?;
    let ipa_path = ipa_dir.join("unity-ios-unsigned.ipa");
    let sha_path = ipa_dir.join("unity-ios-unsigned.ipa.sha256");

    let assets = list_release_assets(http, token, repo_slug, release_id)
        .await
        .unwrap_or_default();
    let ipa_asset = assets.iter().find(|a| a.name == "unity-ios-unsigned.ipa");
    let sha_asset = assets
        .iter()
        .find(|a| a.name == "unity-ios-unsigned.ipa.sha256");

    if let (Some(ipa_asset), Some(sha_asset)) = (ipa_asset, sha_asset) {
        download_release_asset_to_file(token, repo_slug, sha_asset, &sha_path).await?;
        download_release_asset_to_file(token, repo_slug, ipa_asset, &ipa_path).await?;
    } else {
        download_ipa_from_actions_artifact(http, token, repo_slug, run_id, &ipa_dir).await?;
    }

    ensure!(
        ipa_path.is_file() && sha_path.is_file(),
        "产物缺少 IPA 或 SHA-256 校验文件。"
    );

    let manifest = fs::read_to_string(&sha_path)?;
    let actual_sha = crate::unity::sha256_file(&ipa_path)?;
    ensure!(
        verify_sha256_manifest(&manifest, &actual_sha),
        "下载的 IPA 未通过 SHA-256 校验。"
    );

    println!("✅ IPA 已下载并通过校验：{}", ipa_path.display());
    Ok(ipa_path)
}

async fn resolve_release_asset_redirect_url(
    token: &str,
    repo_slug: &str,
    asset_id: u64,
) -> Result<String> {
    let ua = format!("Unity-IPA-Installer/{}", env!("CARGO_PKG_VERSION"));
    let asset_url = format!("{GITHUB_API_BASE}/repos/{repo_slug}/releases/assets/{asset_id}");
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 1..=DOWNLOAD_MAX_ATTEMPTS {
        let client = reqwest::Client::builder()
            .user_agent(&ua)
            .http1_only()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(30))
            .build()?;
        let res = client
            .get(&asset_url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(ACCEPT, "application/octet-stream")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await;
        match res {
            Ok(resp) if resp.status().is_redirection() => {
                let loc = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .context("GitHub 未返回 Release 附件重定向地址")?;
                return Ok(loc.to_owned());
            }
            Ok(resp) => {
                let status = resp.status();
                last_err = Some(anyhow::anyhow!("HTTP {status}"));
                if status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS {
                    break;
                }
            }
            Err(err) => {
                last_err = Some(anyhow::Error::new(err));
            }
        }
        if attempt < DOWNLOAD_MAX_ATTEMPTS {
            tokio::time::sleep(Duration::from_secs((attempt * 2) as u64)).await;
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("无法获取 Release 附件下载地址")))
        .context("请求 Release 附件下载地址失败")
}

async fn download_release_asset_to_file(
    token: &str,
    repo_slug: &str,
    asset: &ReleaseAssetSummary,
    dest_path: &Path,
) -> Result<()> {
    let part_path = dest_path.with_file_name(format!(
        "{}.part",
        dest_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("asset")
    ));
    if part_path.exists() {
        let _ = fs::remove_file(&part_path);
    }

    let total_size = asset.size;
    let total_chunks = if total_size > DOWNLOAD_CHUNK_BYTES {
        total_size.div_ceil(DOWNLOAD_CHUNK_BYTES) as usize
    } else {
        1
    };
    if total_size >= 1024 * 1024 {
        println!(
            "正在从私有 Release 下载 {}（{:.1} MB，分 {} 片 HTTP/1.1 断点下载）...",
            asset.name,
            total_size as f64 / (1024.0 * 1024.0),
            total_chunks
        );
    }

    let mut signed_url = resolve_release_asset_redirect_url(token, repo_slug, asset.id).await?;
    let mut out_file = File::create(&part_path)
        .with_context(|| format!("无法创建临时文件 {}", part_path.display()))?;

    if total_size == 0 || total_chunks == 1 {
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 1..=DOWNLOAD_MAX_ATTEMPTS {
            if attempt > 1 {
                if let Ok(fresh) =
                    resolve_release_asset_redirect_url(token, repo_slug, asset.id).await
                {
                    signed_url = fresh;
                }
            }
            let client = build_transfer_http_client()?;
            let res: Result<Vec<u8>> = async {
                let mut resp = tokio::time::timeout(
                    Duration::from_secs(60),
                    client.get(&signed_url).send(),
                )
                .await
                .context("连接 Release 附件下载服务器超时")?
                .context("下载 Release 附件失败")?
                .error_for_status()?;
                let mut buf = Vec::new();
                while let Some(chunk) = tokio::time::timeout(Duration::from_secs(60), resp.chunk())
                    .await
                    .context("读取 Release 附件数据超时")?
                    .context("读取 Release 附件数据失败")?
                {
                    buf.extend_from_slice(&chunk);
                }
                Ok(buf)
            }
            .await;

            match res {
                Ok(bytes) => {
                    out_file.write_all(&bytes)?;
                    out_file.sync_all()?;
                    last_err = None;
                    break;
                }
                Err(err) => {
                    last_err = Some(err);
                    if attempt < DOWNLOAD_MAX_ATTEMPTS {
                        tokio::time::sleep(Duration::from_secs((attempt * 2) as u64)).await;
                    }
                }
            }
        }
        drop(out_file);
        if let Some(err) = last_err {
            let _ = fs::remove_file(&part_path);
            return Err(err).with_context(|| format!("下载 Release 附件 {} 失败", asset.name));
        }
    } else {
        let mut downloaded_total: u64 = 0;
        for chunk_idx in 0..total_chunks {
            let range_start = (chunk_idx as u64) * DOWNLOAD_CHUNK_BYTES;
            let range_end = (range_start + DOWNLOAD_CHUNK_BYTES - 1).min(total_size - 1);
            let expected_len = (range_end - range_start + 1) as usize;

            let chunk_start_time = Instant::now();
            let mut last_err: Option<anyhow::Error> = None;
            let mut chunk_bytes = Vec::with_capacity(expected_len);

            for attempt in 1..=DOWNLOAD_MAX_ATTEMPTS {
                if chunk_bytes.len() == expected_len {
                    last_err = None;
                    break;
                }
                let resume_start = range_start + chunk_bytes.len() as u64;
                let client = build_transfer_http_client()?;
                let range_header = format!("bytes={resume_start}-{range_end}");
                let res: Result<bool> = async {
                    let mut resp = tokio::time::timeout(
                        Duration::from_secs(25),
                        client.get(&signed_url).header(RANGE, &range_header).send(),
                    )
                    .await
                    .context("连接 Release 附件下载服务器超时")?
                    .context("请求 Release 附件分片失败")?;

                    let status = resp.status();
                    if status == StatusCode::FORBIDDEN || status == StatusCode::GONE {
                        return Ok(true); // signal caller to refresh signed redirect URL
                    }
                    ensure!(
                        status == StatusCode::PARTIAL_CONTENT
                            || (resume_start == 0 && status.is_success()),
                        "下载分片返回异常状态（HTTP {status}）"
                    );
                    while let Some(piece) =
                        tokio::time::timeout(Duration::from_secs(15), resp.chunk())
                            .await
                            .context("读取 Release 附件分片超时")?
                            .context("读取 Release 附件分片失败")?
                    {
                        chunk_bytes.extend_from_slice(&piece);
                        if chunk_bytes.len() >= expected_len {
                            chunk_bytes.truncate(expected_len);
                            break;
                        }
                    }
                    ensure!(
                        chunk_bytes.len() == expected_len,
                        "分片尚未收完（已收 {} / {} 字节）",
                        chunk_bytes.len(),
                        expected_len
                    );
                    Ok(false)
                }
                .await;

                match res {
                    Ok(false) => {
                        last_err = None;
                        break;
                    }
                    Ok(true) => {
                        if let Ok(fresh) =
                            resolve_release_asset_redirect_url(token, repo_slug, asset.id).await
                        {
                            signed_url = fresh;
                        }
                        last_err = Some(anyhow::anyhow!("下载直链已过期，已刷新直链"));
                    }
                    Err(err) => {
                        last_err = Some(err);
                    }
                }

                if attempt < DOWNLOAD_MAX_ATTEMPTS {
                    let wait_secs = (attempt as u64).min(4);
                    eprintln!(
                        "  ⚠️ 下载分片 {}/{total_chunks} 中断（第 {attempt}/{DOWNLOAD_MAX_ATTEMPTS} 次，已保留 {:.1} / {:.1} MB）：{}，{wait_secs} 秒后断点续传...",
                        chunk_idx + 1,
                        chunk_bytes.len() as f64 / (1024.0 * 1024.0),
                        expected_len as f64 / (1024.0 * 1024.0),
                        last_err.as_ref().map(|e| format!("{e:#}")).unwrap_or_default()
                    );
                    tokio::time::sleep(Duration::from_secs(wait_secs)).await;
                }
            }

            if let Some(err) = last_err {
                drop(out_file);
                let _ = fs::remove_file(&part_path);
                return Err(err).with_context(|| {
                    format!(
                        "下载 {} 第 {}/{total_chunks} 分片失败",
                        asset.name,
                        chunk_idx + 1
                    )
                });
            }

            out_file.write_all(&chunk_bytes)?;
            downloaded_total += expected_len as u64;
            let elapsed = chunk_start_time.elapsed().as_secs_f64().max(0.001);
            let speed_kbs = (expected_len as f64 / 1024.0) / elapsed;
            let pct = (downloaded_total as f64 / total_size as f64) * 100.0;
            println!(
                "  [{}/{total_chunks}] 已下载 {:.1} / {:.1} MB ({pct:.1}%) · 本片耗时 {:.1}s（{speed_kbs:.0} KB/s）",
                chunk_idx + 1,
                downloaded_total as f64 / (1024.0 * 1024.0),
                total_size as f64 / (1024.0 * 1024.0),
                elapsed
            );
        }
        out_file.sync_all()?;
        drop(out_file);
    }

    if dest_path.exists() {
        let _ = fs::remove_file(dest_path);
    }
    fs::rename(&part_path, dest_path)
        .with_context(|| format!("无法保存文件到 {}", dest_path.display()))?;
    Ok(())
}

async fn download_ipa_from_actions_artifact(
    http: &reqwest::Client,
    token: &str,
    repo_slug: &str,
    run_id: u64,
    ipa_dir: &Path,
) -> Result<()> {
    let list_url = format!("{GITHUB_API_BASE}/repos/{repo_slug}/actions/runs/{run_id}/artifacts");
    let artifacts: ArtifactsListResponse = github_get(http, token, &list_url)
        .send()
        .await
        .context("查询 GitHub Actions 产物列表失败")?
        .error_for_status()?
        .json()
        .await?;
    let artifact = artifacts
        .artifacts
        .into_iter()
        .find(|a| a.name == "unity-ios-unsigned-ipa" && !a.expired)
        .context("未在 Release 附件或 GitHub Actions 产物中找到有效的 unity-ios-unsigned-ipa。")?;

    let ua = format!("Unity-IPA-Installer/{}", env!("CARGO_PKG_VERSION"));
    let no_redirect_client = reqwest::Client::builder()
        .user_agent(&ua)
        .http1_only()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(60))
        .build()?;
    let transfer_http = build_transfer_http_client()?;

    let zip_part_path = ipa_dir.join("unity-ios-unsigned-artifact.zip.part");
    if zip_part_path.exists() {
        let _ = fs::remove_file(&zip_part_path);
    }

    let mut downloaded: u64 = 0;
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 1..=DOWNLOAD_MAX_ATTEMPTS {
        let attempt_res: Result<()> = async {
            let dl_resp = github_get(&no_redirect_client, token, &artifact.archive_download_url)
                .send()
                .await
                .context("请求 GitHub 产物下载地址失败")?;

            let mut resp = if dl_resp.status().is_redirection() {
                let loc = dl_resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .context("GitHub 未返回产物下载重定向地址")?;
                let mut req = transfer_http.get(loc);
                if downloaded > 0 {
                    req = req.header(RANGE, format!("bytes={downloaded}-"));
                }
                tokio::time::timeout(Duration::from_secs(60), req.send())
                    .await
                    .context("连接 IPA 产物下载服务器超时")?
                    .context("下载 IPA 压缩包失败")?
            } else {
                dl_resp
            };

            let status = resp.status();
            let mut out_file = if downloaded > 0 && status == StatusCode::PARTIAL_CONTENT {
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&zip_part_path)?
            } else if status.is_success() {
                downloaded = 0;
                File::create(&zip_part_path)?
            } else {
                bail!("下载 IPA 产物返回异常状态（HTTP {status}）。");
            };

            let mut next_report = ((downloaded / (10 * 1024 * 1024)) + 1) * (10 * 1024 * 1024);
            while let Some(chunk) = tokio::time::timeout(Duration::from_secs(60), resp.chunk())
                .await
                .context("读取 IPA 压缩包数据超时")?
                .context("读取 IPA 压缩包数据失败")?
            {
                out_file.write_all(&chunk)?;
                downloaded += chunk.len() as u64;
                if downloaded >= next_report {
                    println!(
                        "  已下载产物 {:.1} MB...",
                        downloaded as f64 / (1024.0 * 1024.0)
                    );
                    next_report += 10 * 1024 * 1024;
                }
            }
            out_file.sync_all()?;
            Ok(())
        }
        .await;

        match attempt_res {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(err) => {
                last_err = Some(err);
                if attempt < DOWNLOAD_MAX_ATTEMPTS {
                    let wait_secs = (attempt * 2) as u64;
                    eprintln!(
                        "  ⚠️ 下载 IPA 产物中断（第 {attempt}/{DOWNLOAD_MAX_ATTEMPTS} 次，已下载 {:.1} MB）：{}，{wait_secs} 秒后自动续传...",
                        downloaded as f64 / (1024.0 * 1024.0),
                        last_err.as_ref().map(|e| format!("{e:#}")).unwrap_or_default()
                    );
                    tokio::time::sleep(Duration::from_secs(wait_secs)).await;
                }
            }
        }
    }

    if let Some(err) = last_err {
        let _ = fs::remove_file(&zip_part_path);
        return Err(err).context("下载 GitHub Actions IPA 产物失败");
    }

    let zip_file = File::open(&zip_part_path).context("无法打开下载的 IPA 产物压缩包")?;
    let mut archive = ZipArchive::new(zip_file).context("下载的产物不是有效的 ZIP")?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let rel = entry
            .enclosed_name()
            .context("产物压缩包包含非法路径")?;
        let out_path = ipa_dir.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out = File::create(&out_path)?;
            io::copy(&mut entry, &mut out)?;
        }
    }
    drop(archive);
    let _ = fs::remove_file(&zip_part_path);
    Ok(())
}

fn github_get(http: &reqwest::Client, token: &str, url: &str) -> reqwest::RequestBuilder {
    http.get(url)
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .header(ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
}

fn github_post(http: &reqwest::Client, token: &str, url: &str) -> reqwest::RequestBuilder {
    github_post_with_version(http, token, url, "2022-11-28")
}

fn github_post_with_version(
    http: &reqwest::Client,
    token: &str,
    url: &str,
    api_version: &str,
) -> reqwest::RequestBuilder {
    http.post(url)
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .header(ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", api_version)
}

fn build_workflow_dispatch_request(
    http: &reqwest::Client,
    token: &str,
    repo_slug: &str,
    default_branch: &str,
    tag: &str,
    sha256: &str,
    with_run_details: bool,
) -> reqwest::RequestBuilder {
    let url = format!(
        "{GITHUB_API_BASE}/repos/{repo_slug}/actions/workflows/{WORKFLOW_FILE_NAME}/dispatches"
    );
    let api_version = if with_run_details {
        "2026-03-10"
    } else {
        "2022-11-28"
    };
    let mut payload = json!({
        "ref": default_branch,
        "inputs": {
            "release_tag": tag,
            "archive_sha256": sha256
        }
    });
    if with_run_details {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("return_run_details".to_owned(), json!(true));
        }
    }
    github_post_with_version(http, token, &url, api_version).json(&payload)
}

fn github_put(http: &reqwest::Client, token: &str, url: &str) -> reqwest::RequestBuilder {
    http.put(url)
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .header(ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
}

fn translate_run_status(status: &str) -> &'static str {
    match status {
        "queued" => "排队等待 macOS 运行器...",
        "in_progress" => "正在云端编译 Xcode 工程...",
        "completed" => "编译流程已结束",
        _ => "处理中...",
    }
}

pub fn validate_repo_slug(slug: &str) -> bool {
    let Some((owner, repo)) = slug.split_once('/') else {
        return false;
    };
    if owner.is_empty() || repo.is_empty() || repo == "." || repo == ".." {
        return false;
    }
    let owner_ok = owner.as_bytes()[0].is_ascii_alphanumeric()
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let repo_ok = repo
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    owner_ok && repo_ok
}

pub fn normalize_newlines_equal(a: &str, b: &str) -> bool {
    a.replace("\r\n", "\n") == b.replace("\r\n", "\n")
}

pub fn archive_part_count(file_len: u64, chunk_size: usize) -> usize {
    if file_len == 0 || chunk_size == 0 || file_len <= chunk_size as u64 {
        return 1;
    }
    file_len.div_ceil(chunk_size as u64) as usize
}

pub fn archive_asset_name(part_index: usize, total_parts: usize) -> String {
    if total_parts <= 1 {
        "unity-ios-xcode.tar.gz".to_owned()
    } else {
        format!("unity-ios-xcode.tar.gz.part{part_index:04}")
    }
}

pub fn strip_upload_url_template(upload_url: &str) -> &str {
    upload_url
        .split_once('{')
        .map(|(base, _)| base)
        .unwrap_or(upload_url)
}

pub fn verify_sha256_manifest(manifest_text: &str, actual_sha256: &str) -> bool {
    manifest_text.trim() == format!("{actual_sha256}  unity-ios-unsigned.ipa")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_repo_slugs() {
        assert!(validate_repo_slug("octocat/unity-ios-builds"));
        assert!(validate_repo_slug("user-1/Repo.Name_2"));
        assert!(!validate_repo_slug("invalid"));
        assert!(!validate_repo_slug("-bad/repo"));
        assert!(!validate_repo_slug("owner/.."));
        assert!(!validate_repo_slug("owner/a/b"));
    }

    #[test]
    fn normalizes_crlf_and_lf() {
        assert!(normalize_newlines_equal("a\r\nb\r\n", "a\nb\n"));
        assert!(!normalize_newlines_equal("a\nb\n", "a\nc\n"));
    }

    #[test]
    fn computes_archive_part_counts_and_names() {
        assert_eq!(archive_part_count(1024, 8 * 1024 * 1024), 1);
        assert_eq!(archive_part_count(8 * 1024 * 1024, 8 * 1024 * 1024), 1);
        assert_eq!(archive_part_count(8 * 1024 * 1024 + 1, 8 * 1024 * 1024), 2);
        assert_eq!(archive_part_count(249_541_410, 8 * 1024 * 1024), 30);

        assert_eq!(archive_asset_name(0, 1), "unity-ios-xcode.tar.gz");
        assert_eq!(archive_asset_name(0, 30), "unity-ios-xcode.tar.gz.part0000");
        assert_eq!(archive_asset_name(29, 30), "unity-ios-xcode.tar.gz.part0029");
    }

    #[test]
    fn strips_upload_url_template() {
        assert_eq!(
            strip_upload_url_template("https://uploads.github.com/repos/a/b/releases/1/assets{?name,label}"),
            "https://uploads.github.com/repos/a/b/releases/1/assets"
        );
    }

    #[test]
    fn checks_oauth_scopes() {
        assert!(has_required_scopes("repo, workflow"));
        assert!(has_required_scopes("read:user, repo, workflow"));
        assert!(!has_required_scopes("repo"));
        assert!(!has_required_scopes("workflow"));
    }

    #[test]
    fn verifies_sha256_manifest() {
        let sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(verify_sha256_manifest(&format!("{sha}  unity-ios-unsigned.ipa\n"), sha));
        assert!(!verify_sha256_manifest(&format!("{sha}  other.ipa"), sha));
    }

    #[test]
    fn token_dpapi_round_trip() -> Result<()> {
        let token = "example-synthetic-token-123456";
        let encrypted = crate::pairing::crypt(token.as_bytes(), true)?;
        let decrypted = crate::pairing::crypt(&encrypted, false)?;
        assert_eq!(std::str::from_utf8(&decrypted)?, token);
        Ok(())
    }

    #[test]
    fn dispatch_request_sets_single_api_version_header() -> Result<()> {
        let http = build_http_client()?;
        let sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        let req_new = build_workflow_dispatch_request(
            &http,
            "token",
            "owner/repo",
            "main",
            "tag-1",
            sha,
            true,
        )
        .build()?;
        let versions_new: Vec<_> = req_new.headers().get_all("X-GitHub-Api-Version").iter().collect();
        assert_eq!(versions_new.len(), 1);
        assert_eq!(versions_new[0], "2026-03-10");

        let req_legacy = build_workflow_dispatch_request(
            &http,
            "token",
            "owner/repo",
            "main",
            "tag-1",
            sha,
            false,
        )
        .build()?;
        let versions_legacy: Vec<_> = req_legacy
            .headers()
            .get_all("X-GitHub-Api-Version")
            .iter()
            .collect();
        assert_eq!(versions_legacy.len(), 1);
        assert_eq!(versions_legacy[0], "2022-11-28");
        Ok(())
    }
}

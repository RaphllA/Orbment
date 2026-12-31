//! User-initiated updates only. No timer, startup request, background service or IPC action.
mod package;
use super::{App, Event, send_event};
use anyhow::{Context, Result, bail, ensure};
use orbment_ui::UpdateView;
pub(super) use package::Install;
use reqwest::{Client, Url, redirect};
use ring::digest;
use serde::Deserialize;
use std::{
    io::{Seek, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use windows::Win32::UI::WindowsAndMessaging::PostQuitMessage;

const API: &str = "https://api.github.com/repos/RaphllA/Orbment/releases/latest";
const RELEASES: &str = "https://github.com/RaphllA/Orbment/releases/download";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_ZIP: u64 = 256 * 1024 * 1024;

#[derive(Deserialize)]
struct Metadata {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    body: Option<String>,
    assets: Vec<Asset>,
}
#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}
#[derive(Clone)]
pub struct Release {
    tag: String,
    notes: String,
    size: u64,
    digest: String,
    url: String,
}

fn version(s: &str) -> Result<[u32; 3]> {
    let mut parts = s.split('.');
    let mut result = [0; 3];
    for part in &mut result {
        let n = parts.next().context("版本号格式无效")?;
        ensure!(
            !n.is_empty()
                && n.bytes().all(|b| b.is_ascii_digit())
                && (n.len() == 1 || !n.starts_with('0')),
            "版本号格式无效"
        );
        *part = n.parse().context("版本号格式无效")?;
    }
    ensure!(parts.next().is_none(), "仅支持稳定版本");
    Ok(result)
}

fn parse_release(bytes: &[u8], current: &str) -> Result<Option<Release>> {
    let metadata: Metadata = serde_json::from_slice(bytes).context("无法读取 GitHub 版本信息")?;
    let tag = metadata.tag_name;
    ensure!(!metadata.draft && !metadata.prerelease, "仅支持正式版");
    if version(tag.strip_prefix('v').context("无效版本标签")?)? <= version(current)? {
        return Ok(None);
    }
    let name = format!("Orbment-{tag}-windows-x64-portable.zip");
    let mut assets = metadata.assets.into_iter().filter(|a| a.name == name);
    let asset = assets.next().context("该版本尚无 Windows x64 便携包")?;
    ensure!(
        assets.next().is_none() && (1..=MAX_ZIP).contains(&asset.size),
        "发布包大小或数量异常"
    );
    let hash = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .context("缺少 GitHub SHA-256 校验值")?;
    ensure!(
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "发布包校验值异常"
    );
    Ok(Some(Release {
        url: format!("{RELEASES}/{tag}/{name}"),
        tag,
        notes: metadata
            .body
            .unwrap_or_default()
            .chars()
            .take(4096)
            .collect(),
        size: asset.size,
        digest: hash.to_ascii_lowercase(),
    }))
}

fn allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && matches!(
            url.host_str(),
            Some(
                "github.com"
                    | "api.github.com"
                    | "release-assets.githubusercontent.com"
                    | "objects.githubusercontent.com"
            )
        )
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("Orbment/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(12))
        .read_timeout(Duration::from_secs(30))
        .https_only(true)
        .referer(false)
        .redirect(redirect::Policy::custom(|attempt| {
            if attempt.previous().len() < 5 && allowed(attempt.url()) {
                attempt.follow()
            } else {
                attempt.error("非 GitHub 下载地址或跳转次数过多")
            }
        }))
        .build()?)
}

async fn latest(client: &Client, current: &str) -> Result<Option<Release>> {
    let mut resp = client
        .get(API)
        .timeout(Duration::from_secs(25))
        .send()
        .await?
        .error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= 1024 * 1024, "版本信息过大");
        bytes.extend_from_slice(&chunk);
    }
    parse_release(&bytes, current)
}

async fn download(
    client: &Client,
    release: &Release,
    mut progress: impl FnMut(u64),
) -> Result<std::fs::File> {
    let mut resp = client
        .get(&release.url)
        .timeout(Duration::from_secs(600))
        .send()
        .await?
        .error_for_status()?;
    ensure!(
        resp.content_length().is_none_or(|len| len == release.size),
        "下载长度与发布记录不一致"
    );
    let mut file = tempfile::tempfile()?;
    let mut digest = digest::Context::new(&digest::SHA256);
    let mut received = 0_u64;
    let mut last = Instant::now();
    while let Some(chunk) = resp.chunk().await? {
        received += chunk.len() as u64;
        ensure!(received <= release.size, "下载内容过长");
        digest.update(&chunk);
        file.write_all(&chunk)?;
        if last.elapsed() >= Duration::from_millis(100) || received == release.size {
            progress(received);
            last = Instant::now();
        }
    }
    ensure!(received == release.size, "下载中断，文件不完整");
    let hash = digest
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    ensure!(hash == release.digest, "SHA-256 校验失败，已放弃安装");
    file.rewind()?;
    Ok(file)
}

pub enum Message {
    Checked(Option<Release>),
    Progress(u64),
    Ready(Install),
    Failed(String),
}

#[derive(Default)]
pub(super) struct Updater {
    view: UpdateView,
    release: Option<Release>,
    active: Option<Arc<AtomicBool>>,
    ready: Option<Install>,
    pub(super) installing: Option<Install>,
}

impl Updater {
    fn cancel(&mut self) {
        if let Some(stop) = self.active.take() {
            stop.store(true, Ordering::Release);
        }
        self.ready = None;
        self.view = UpdateView::Idle;
        self.release = None;
    }
    fn offer(&mut self, message: String) {
        self.view = match &self.release {
            Some(r) => UpdateView::Available {
                tag: r.tag.clone(),
                notes: r.notes.clone(),
                size: r.size,
                message,
            },
            None => UpdateView::Error(message),
        };
    }
}

impl App {
    pub(super) fn sync_update(&self) {
        if let Some(host) = &self.settings {
            host.set_update_view(self.updater.view.clone());
        }
    }
    fn update_blocked(&self) -> Option<&'static str> {
        if self.vision.borrow().busy_for_update() {
            Some("请先结束截图、录屏或导出，并关闭贴图和编辑窗口。")
        } else if self.collage.unsaved() {
            Some("请先保存或关闭未保存的拼图工程。")
        } else {
            None
        }
    }
    fn begin_install(&mut self) {
        if self.updater.ready.is_none() {
            return;
        }
        let reason = self.update_blocked();
        let viewing = self
            .settings
            .as_ref()
            .is_some_and(|host| host.showing_update_page());
        if reason.is_some() || !viewing {
            self.updater.view =
                UpdateView::Ready(reason.unwrap_or("下载完成，确认后重启安装。").into());
        } else {
            self.updater.installing = self.updater.ready.take();
            unsafe { PostQuitMessage(0) };
        }
    }
    pub(super) fn update_message(&mut self, id: Arc<AtomicBool>, msg: Message) {
        if !self
            .updater
            .active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, &id))
        {
            return;
        }
        if !matches!(msg, Message::Progress(_)) {
            self.updater.active = None;
        }
        match msg {
            Message::Checked(None) => self.updater.view = UpdateView::Current,
            Message::Checked(Some(r)) => {
                self.updater.release = Some(r);
                self.updater.offer(String::new());
            }
            Message::Progress(value) => {
                if let UpdateView::Downloading { received, .. } = &mut self.updater.view {
                    *received = value;
                }
            }
            Message::Ready(install) => {
                self.updater.ready = Some(install);
                self.begin_install();
            }
            Message::Failed(error) => self.updater.offer(error),
        }
        self.sync_update();
    }
    pub(super) fn manual_update(&mut self, action: &str) -> Result<()> {
        if self.updater.installing.is_some() {
            return Ok(());
        }
        match action {
            "update.cancel" => {
                self.updater.cancel();
                self.sync_update();
                return Ok(());
            }
            "update.install" => {
                self.begin_install();
                self.sync_update();
                return Ok(());
            }
            "update.check" | "update.download" => {}
            _ => bail!("未知更新操作"),
        }
        if self.updater.active.is_some() || self.updater.ready.is_some() {
            return Ok(());
        }
        let release = if action == "update.download" {
            if let Some(reason) = self.update_blocked() {
                self.updater.offer(reason.into());
                self.sync_update();
                return Ok(());
            }
            Some(self.updater.release.clone().context("请先检查更新")?)
        } else {
            None
        };
        let data_dir = self.ctx.data_dir.clone();
        let view = if let Some(r) = &release {
            UpdateView::Downloading {
                size: r.size,
                received: 0,
            }
        } else {
            self.updater.release = None;
            UpdateView::Checking
        };
        let sender = self.events.clone();
        let hwnd = self.hwnd.0 as usize;
        let id = Arc::new(AtomicBool::new(false));
        let token = id.clone();
        std::thread::Builder::new()
            .name("orbment-manual-update".into())
            .spawn(move || {
                let post = |msg| send_event(&sender, hwnd, Event::Update(token.clone(), msg));
                let result = run_request(release, data_dir, &token, post);
                if !token.load(Ordering::Acquire) {
                    post(result.unwrap_or_else(|e| Message::Failed(format!("{e:#}"))));
                }
            })?;
        self.updater.active = Some(id);
        self.updater.view = view;
        self.sync_update();
        Ok(())
    }
}

fn run_request(
    release: Option<Release>,
    data_dir: PathBuf,
    stop: &AtomicBool,
    post: impl Fn(Message),
) -> Result<Message> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let fetch = async {
        let client = client()?;
        match release {
            Some(r) => {
                let zip = download(&client, &r, |n| post(Message::Progress(n))).await?;
                let exe = std::env::current_exe()?;
                let install = Install::prepare(zip, exe, data_dir, stop)?;
                Ok(Message::Ready(install))
            }
            None => Ok(Message::Checked(latest(&client, VERSION).await?)),
        }
    };
    runtime.block_on(async{
        tokio::select!{
            result=fetch=>result,
            _=async {while !stop.load(Ordering::Acquire){tokio::time::sleep(Duration::from_millis(100)).await;}}=>bail!("已取消")
        }
    }).map_err(|err:anyhow::Error| if let Some(e)=err.downcast_ref::<reqwest::Error>(){
        if e.is_timeout(){anyhow::anyhow!("连接 GitHub 超时，请稍后重试。")}
        else if let Some(status)=e.status(){anyhow::anyhow!("GitHub 请求失败（{status}），请稍后重试。")}
        else {anyhow::anyhow!("无法连接 GitHub，请检查网络。")}
    }else{err})
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn release() -> serde_json::Value {
        json!({"tag_name":"v0.2.10","draft":false,"prerelease":false,"assets":[
            {"name":"Orbment-v0.2.10-windows-x64-portable.zip","size":350,"digest":format!("sha256:{}","a".repeat(64))}
        ]})
    }

    #[test]
    fn checks_only_newer_stable_windows_builds() -> Result<()> {
        let json = release().to_string();
        assert!(parse_release(json.as_bytes(), "0.2.9")?.is_some());
        assert!(parse_release(json.as_bytes(), "0.2.10")?.is_none());
        assert!(parse_release(json.as_bytes(), "1.0.0")?.is_none());
        for field in ["draft", "prerelease"] {
            let mut meta = release();
            meta[field] = json!(true);
            assert!(parse_release(meta.to_string().as_bytes(), "0.1.0").is_err());
        }
        for (key, value) in [
            ("name", json!("wrong.zip")),
            ("size", json!(0)),
            ("digest", json!("sha256:00")),
        ] {
            let mut meta = release();
            meta["assets"][0][key] = value;
            assert!(parse_release(meta.to_string().as_bytes(), "0.1.0").is_err());
        }
        assert!(!allowed(&Url::parse(
            "https://github.com.example.org/download"
        )?));
        assert!(!allowed(&Url::parse("http://github.com/download")?));
        Ok(())
    }
}

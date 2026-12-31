//! Only the release's known files are installed. Never unpack into a live data directory.
use anyhow::{Context, Result, bail, ensure};
use ring::digest::{self, Digest};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{Read, Write},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use tempfile::{Builder, TempDir};
use windows::{
    Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetWindowThreadProcessId, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_NULL,
    },
    core::w,
};
use zip::ZipArchive;
fn file_digest(path: &Path) -> Result<Digest> {
    let mut file = File::open(path)?;
    let mut digest = digest::Context::new(&digest::SHA256);
    let mut buf = vec![0; 128 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(digest.finish());
        }
        digest.update(&buf[..n]);
    }
}

const APP_FILES: &[&str] = &[
    "orbment.exe",
    "assets/locales/zh-CN.toml",
    "README.md",
    "LICENSE",
    "THIRD-PARTY-NOTICES.txt",
    "licenses/Apache-2.0.txt",
    "licenses/DEPENDENCIES.txt",
    "licenses/RUST-STANDARD-LIBRARY.html",
    "licenses/ONNX-Runtime-LICENSE.txt",
    "licenses/ONNX-Runtime-ThirdPartyNotices.txt",
];
const MODELS: &[&str] = &[
    "models/PP-OCRv6_det_small.onnx",
    "models/PP-OCRv6_rec_small.onnx",
    "models/ppocr_v6_keys.txt",
    "models/onnxruntime.dll",
];
const LIMIT: u64 = 512 * 1024 * 1024;
const REPARSE: u32 = 0x400;

fn check_path(root: &Path, relative: &str) -> Result<()> {
    let mut path = root.to_path_buf();
    for part in Path::new(relative).components() {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) => ensure!(
                meta.file_attributes() & REPARSE == 0,
                "更新目标包含链接，已停止安装"
            ),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

struct Area {
    root: PathBuf,
    staging: TempDir,
}

impl Area {
    fn new(root: PathBuf) -> Result<Self> {
        let staging = Builder::new()
            .prefix(".orbment-stage-")
            .tempdir_in(&root)
            .context("目录不可写，请确认安装目录权限")?;
        Ok(Self { root, staging })
    }
    fn stage(&self, name: &str) -> PathBuf {
        self.staging.path().join(name)
    }
    fn backup(&self) -> Result<PathBuf> {
        check_path(&self.root, "backups")?;
        let dir = self.root.join("backups");
        fs::create_dir_all(&dir)?;
        Ok(Builder::new()
            .prefix(concat!("before-update-v", env!("CARGO_PKG_VERSION"), "-"))
            .tempdir_in(dir)?
            .keep())
    }
}

pub struct Install {
    app: Area,
    data: Area,
    hashes: HashMap<String, Digest>,
}

impl Install {
    pub(super) fn prepare(
        file: File,
        exe: PathBuf,
        dir: PathBuf,
        stop: &AtomicBool,
    ) -> Result<Self> {
        ensure!(
            exe.file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("orbment.exe")),
            "请使用原始文件名 orbment.exe 再更新"
        );
        let app = Area::new(exe.parent().context("无效的安装位置")?.to_owned())?;
        let data = Area::new(dir)?;
        let mut archive = ZipArchive::new(file).context("无法打开更新包")?;
        ensure!(
            archive.len() == APP_FILES.len() + MODELS.len() + 1
                && !archive.has_overlapping_files()?,
            "安装包结构异常"
        );
        let mut names = HashSet::new();
        let mut hashes = HashMap::new();
        let mut left = LIMIT;
        let mut buffer = vec![0; 128 * 1024];
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i)?;
            let raw = std::str::from_utf8(entry.name_raw())?.to_owned();
            ensure!(
                entry.is_file()
                    && !entry.is_symlink()
                    && !entry.encrypted()
                    && names.insert(raw.clone()),
                "更新包包含异常文件"
            );
            if raw == "portable.flag" {
                ensure!(entry.size() == 0, "无效的便携标记");
                // Keep the original portable / custom data-directory mode.
                continue;
            }
            let (area, name) = if APP_FILES.contains(&raw.as_str()) {
                (&app, raw.as_str())
            } else if let Some(model) = raw
                .strip_prefix("OrbmentData/")
                .filter(|f| MODELS.contains(f))
            {
                (&data, model)
            } else {
                bail!("更新包包含未知文件，已停止安装")
            };
            check_path(&area.root, name)?;
            let dest = area.stage(name);
            fs::create_dir_all(dest.parent().unwrap())?;
            let mut out = File::create_new(dest)?;
            let size = entry.size();
            ensure!(size > 0 && size <= left, "解压大小异常");
            let mut wrote = 0;
            let mut digest = digest::Context::new(&digest::SHA256);
            loop {
                ensure!(!stop.load(Ordering::Acquire), "已取消");
                let n = entry.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                wrote += n as u64;
                ensure!(wrote <= size, "解压大小异常");
                out.write_all(&buffer[..n])?;
                digest.update(&buffer[..n]);
            }
            ensure!(wrote == size, "文件不完整");
            out.sync_all()?;
            hashes.insert(name.to_owned(), digest.finish());
            left -= wrote;
        }
        Ok(Self { app, data, hashes })
    }

    // The event loop, clipboard writer and database have shut down by this point.
    fn replace(&self, log: &mut Vec<Change>) -> Result<PathBuf> {
        let app_backup = self.app.backup()?;
        let data_backup = self.data.backup()?;
        for name in ["config.toml", "orbment.db"] {
            check_path(&self.data.root, name)?;
            let path = self.data.root.join(name);
            if path.try_exists()? {
                fs::copy(&path, data_backup.join(name)).context("备份设置或数据库失败")?;
            }
        }
        for (area, backup, files) in [
            (&self.data, &data_backup, MODELS),
            (&self.app, &app_backup, APP_FILES),
        ] {
            for name in files.iter().rev() {
                check_path(&area.root, name)?;
                let dest = area.root.join(name);
                let source = area.stage(name);
                // A verified package may have been waiting while the user finished editing.
                check_path(area.staging.path(), name)?;
                let expected = self.hashes.get(*name).context("缺少已验证的文件")?;
                ensure!(
                    file_digest(&source)?.as_ref() == expected.as_ref(),
                    "待安装文件已变化，已中止更新"
                );
                if dest.is_file() && file_digest(&dest)?.as_ref() == expected.as_ref() {
                    continue;
                }
                let backup = backup.join(name);
                fs::create_dir_all(dest.parent().unwrap())?;
                let previous = if dest.try_exists()? {
                    ensure!(dest.is_file(), "目标文件位置已被目录占用");
                    fs::create_dir_all(backup.parent().unwrap())?;
                    fs::rename(&dest, &backup)
                        .with_context(|| format!("无法备份 {name}，文件可能正在使用"))?;
                    Some(backup)
                } else {
                    None
                };
                log.push(Change {
                    dest: dest.clone(),
                    previous,
                    replacement: source.clone(),
                });
                fs::rename(source, dest).with_context(|| format!("无法安装 {name}"))?;
            }
        }
        Ok(data_backup)
    }
    fn launch(&self) -> Result<Child> {
        Command::new(self.app.root.join("orbment.exe"))
            .current_dir(&self.app.root)
            .arg("--data-dir")
            .arg(&self.data.root)
            .spawn()
            .context("无法重新启动 Orbment")
    }

    fn install_with(
        &self,
        verify: impl FnOnce() -> Result<()>,
        restart: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let mut log = Vec::new();
        let mut attempted_start = false;
        let mut data_backup = None;
        let result = (|| -> Result<()> {
            data_backup = Some(self.replace(&mut log)?);
            attempted_start = true;
            verify()
        })();
        if let Err(error) = result {
            // Never replace a new process's files while it may still be using them.
            if error.is::<ChildStillRunning>() {
                return Err(error);
            }
            let mut problems = Vec::new();
            for change in log.into_iter().rev() {
                if let Err(e) = change.undo() {
                    problems.push(e.to_string());
                }
            }
            if attempted_start
                && let Some(dir) = data_backup
                && let Err(e) = self.restore_data(&dir)
            {
                problems.push(e.to_string());
            }
            if !problems.is_empty() {
                bail!(
                    "更新失败（{error:#}），部分文件未恢复。请检查程序及数据目录下的 backups。{}",
                    problems.join("；")
                );
            }
            restart().with_context(|| {
                format!("更新失败（{error:#}），请从原安装目录重新启动 Orbment")
            })?;
            return Err(error.context("更新失败，已保留原版本"));
        }
        Ok(())
    }

    fn restore_data(&self, backup: &Path) -> Result<()> {
        for name in [
            "config.toml",
            "orbment.db",
            "orbment.db-shm",
            "orbment.db-wal",
        ] {
            let path = self.data.root.join(name);
            let old = backup.join(name);
            if path.try_exists()? {
                fs::rename(&path, backup.join(format!("failed-{name}")))?;
            }
            if old.try_exists()? {
                fs::copy(old, path)?;
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<()> {
        self.install_with(
            || {
                let mut child = self.launch()?;
                let start = Instant::now();
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) => bail!("新版提前退出（{status}）"),
                        Err(_) => return Err(ChildStillRunning.into()),
                        Ok(None) => {}
                    }
                    if host_ready(child.id()) {
                        return Ok(());
                    }
                    if start.elapsed() > Duration::from_secs(45) {
                        if child.kill().is_err() || child.wait().is_err() {
                            return Err(ChildStillRunning.into());
                        }
                        bail!("新版启动超时")
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            },
            || self.launch().map(|_| ()),
        )
    }
}
#[derive(Debug)]
struct ChildStillRunning;
impl std::fmt::Display for ChildStillRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("无法确认新进程已退出，已暂停回退。旧文件和数据备份保留在 backups 中。")
    }
}
impl std::error::Error for ChildStillRunning {}
struct Change {
    dest: PathBuf,
    previous: Option<PathBuf>,
    replacement: PathBuf,
}
impl Change {
    fn undo(self) -> Result<()> {
        if self.dest.try_exists()? {
            fs::rename(&self.dest, self.replacement)?;
        }
        if let Some(old) = self.previous {
            fs::rename(old, self.dest)?;
        }
        Ok(())
    }
}
fn host_ready(pid: u32) -> bool {
    unsafe {
        let Ok(hwnd) = FindWindowW(w!("Orbment.Host"), None) else {
            return false;
        };
        let mut owner = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut owner));
        owner == pid
            && SendMessageTimeoutW(
                hwnd,
                WM_NULL,
                Default::default(),
                Default::default(),
                SMTO_ABORTIFHUNG,
                300,
                None,
            )
            .0 != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::{client, download, latest};
    use zip::write::SimpleFileOptions;

    fn archive(replace: &str) -> Result<File> {
        let mut zip = zip::ZipWriter::new(tempfile::tempfile()?);
        for name in APP_FILES {
            let n = if *name == "README.md" { replace } else { name };
            zip.start_file(n, SimpleFileOptions::default())?;
            zip.write_all(b"new")?;
        }
        for name in MODELS {
            zip.start_file(format!("OrbmentData/{name}"), SimpleFileOptions::default())?;
            zip.write_all(b"new-model")?;
        }
        zip.start_file("portable.flag", SimpleFileOptions::default())?;
        Ok(zip.finish()?)
    }
    fn fixture() -> Result<(TempDir, PathBuf, PathBuf)> {
        let temp = tempfile::tempdir()?;
        let exe = temp.path().join("app/orbment.exe");
        let data = temp.path().join("自定义 data");
        fs::create_dir_all(exe.parent().unwrap())?;
        fs::create_dir_all(data.join("models"))?;
        fs::write(&exe, b"old")?;
        fs::write(data.join(MODELS[0]), b"existing model")?;
        fs::write(data.join("config.toml"), b"settings")?;
        fs::write(data.join("orbment.db"), b"history")?;
        Ok((temp, exe, data))
    }

    #[test]
    fn rejects_non_package_files_and_cancellation() -> Result<()> {
        let (_root, exe, data) = fixture()?;
        for (path, cancel) in [
            ("../unexpected", false),
            ("OrbmentData/config.toml", false),
            ("README.md", true),
        ] {
            assert!(
                Install::prepare(
                    archive(path)?,
                    exe.clone(),
                    data.clone(),
                    &AtomicBool::new(cancel)
                )
                .is_err()
            );
        }
        assert_eq!(fs::read(&exe)?, b"old");
        assert_eq!(fs::read(data.join("config.toml"))?, b"settings");
        Ok(())
    }
    #[test]
    fn failed_start_restores_app_models_and_data_before_restarting() -> Result<()> {
        let (_root, exe, data) = fixture()?;
        let install = Install::prepare(
            archive("README.md")?,
            exe.clone(),
            data.clone(),
            &AtomicBool::new(false),
        )?;
        let mut restarted = false;
        let result = install.install_with(
            || {
                assert_eq!(fs::read(&exe)?, b"new");
                fs::write(data.join("orbment.db"), b"incomplete migration")?;
                fs::write(data.join("config.toml"), b"changed")?;
                bail!("simulated start error")
            },
            || {
                assert_eq!(fs::read(&exe)?, b"old");
                assert_eq!(fs::read(data.join(MODELS[0]))?, b"existing model");
                assert_eq!(fs::read(data.join("orbment.db"))?, b"history");
                assert_eq!(fs::read(data.join("config.toml"))?, b"settings");
                assert!(!data.join(MODELS[1]).exists());
                restarted = true;
                Ok(())
            },
        );
        assert!(result.is_err() && restarted);
        Ok(())
    }
    #[test]
    fn changed_staged_file_is_not_launched() -> Result<()> {
        let (_root, exe, data) = fixture()?;
        let install = Install::prepare(
            archive("README.md")?,
            exe.clone(),
            data.clone(),
            &AtomicBool::new(false),
        )?;
        fs::write(install.app.stage("orbment.exe"), b"changed")?;
        assert!(
            install
                .install_with(|| panic!("must not launch"), || Ok(()))
                .is_err()
        );
        assert_eq!(fs::read(&exe)?, b"old");
        assert_eq!(fs::read(data.join(MODELS[0]))?, b"existing model");
        Ok(())
    }
    #[test]
    fn locked_executable_rolls_back_partial_update() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let (_root, exe, data) = fixture()?;
        let install = Install::prepare(
            archive("README.md")?,
            exe.clone(),
            data.clone(),
            &AtomicBool::new(false),
        )?;
        let _lock = File::options().read(true).share_mode(1).open(&exe)?;
        assert!(
            install
                .install_with(|| panic!("must not launch"), || Ok(()))
                .is_err()
        );
        assert_eq!(fs::read(&exe)?, b"old");
        assert_eq!(fs::read(data.join(MODELS[0]))?, b"existing model");
        assert!(!exe.with_file_name("README.md").exists());
        Ok(())
    }

    #[test]
    fn replace_running_portable_executable() -> Result<()> {
        // A child copy of this test binary runs as the old portable exe; only its
        // sandbox is ever renamed. The original test process holds the TempDir.
        const KEY: &str = "ORBMENT_TEST_INSTALL_ROOT";
        if let Some(root) = std::env::var_os(KEY) {
            let root = PathBuf::from(root);
            let exe = root.join("app/orbment.exe");
            ensure!(
                exe == std::env::current_exe()? && root.join("test-marker").is_file(),
                "not sandbox"
            );
            let data = root.join("自定义 data");
            let install = Install::prepare(
                archive("README.md")?,
                exe.clone(),
                data.clone(),
                &AtomicBool::new(false),
            )?;
            install.install_with(
                || {
                    assert_eq!(fs::read(&exe)?, b"new");
                    assert_eq!(fs::read(data.join("config.toml"))?, b"settings");
                    assert_eq!(fs::read(data.join("orbment.db"))?, b"history");
                    Ok(())
                },
                || panic!("unexpected rollback"),
            )?;
            return Ok(());
        }
        let (root, exe, _data) = fixture()?;
        fs::write(root.path().join("test-marker"), [])?;
        fs::copy(std::env::current_exe()?, &exe)?;
        let output = Command::new(&exe)
            .env(KEY, root.path())
            .args([
                "--exact",
                "update::package::tests::replace_running_portable_executable",
            ])
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(fs::read(exe)?, b"new");
        Ok(())
    }

    #[test]
    #[ignore = "connects to public GitHub Releases in an isolated directory"]
    fn real_release_upgrade() -> Result<()> {
        let (_root, exe, data) = fixture()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let file = runtime.block_on(async {
            let c = client()?;
            let r = latest(&c, "0.1.0").await?.context("missing release")?;
            let mut progress = 0;
            let f = download(&c, &r, |n| progress = n).await?;
            assert_eq!(progress, r.size);
            println!("Verified {} ({} bytes)", r.tag, r.size);
            Ok::<_, anyhow::Error>(f)
        })?;
        let install = Install::prepare(file, exe.clone(), data.clone(), &AtomicBool::new(false))?;
        install.install_with(
            || {
                assert!(fs::metadata(&exe)?.len() > 1_000_000);
                assert_eq!(fs::read(data.join("orbment.db"))?, b"history");
                assert_eq!(fs::read(data.join("config.toml"))?, b"settings");
                assert!(!exe.with_file_name("portable.flag").exists());
                for filename in MODELS {
                    assert!(fs::metadata(data.join(filename))?.len() > 1000);
                }
                ensure!(
                    Command::new(&exe)
                        .current_dir(exe.parent().unwrap())
                        .arg("--render-ui-previews")
                        .arg(data.join("preview"))
                        .status()?
                        .success(),
                    "upgraded app did not run"
                );
                assert!(data.join("preview/02-settings-audio.png").exists());
                Ok(())
            },
            || Ok(()),
        )?;
        Ok(())
    }
}

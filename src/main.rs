use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use reqwest::blocking::{Client, Response};
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE,
};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;
use tempfile::NamedTempFile;

mod progress;
use progress::Progress;

#[derive(Parser)]
#[command(version, about = "支持分段并行下载和断点续传的 HTTP 下载工具")]
struct Args {
    /// 一个或多个 HTTP 或 HTTPS 下载地址
    #[arg(required = true)]
    urls: Vec<Url>,
    /// 并行分段数
    #[arg(short = 'c', long, default_value_t = 16, value_parser = clap::value_parser!(u16).range(1..=256))]
    connections: u16,
    /// 输出文件路径，按下载地址的顺序逐个指定
    #[arg(short = 'n', long, required = true)]
    names: Vec<PathBuf>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Download {
    url: String,
    resolved_url: String,
    length: u64,
    segments: u16,
    validator: Option<Validator>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Validator {
    Etag(String),
    LastModified(String),
}

impl Validator {
    fn from_response(response: &Response) -> Option<Self> {
        let headers = response.headers();
        if let Some(etag) = headers.get(ETAG).and_then(|value| value.to_str().ok()) {
            if etag.starts_with('"') && etag.ends_with('"') {
                return Some(Self::Etag(etag.to_owned()));
            }
        }
        headers
            .get(LAST_MODIFIED)
            .and_then(|value| value.to_str().ok())
            .map(|value| Self::LastModified(value.to_owned()))
    }

    fn value(&self) -> &str {
        match self {
            Self::Etag(value) | Self::LastModified(value) => value,
        }
    }

    fn matches(&self, response: &Response) -> bool {
        let name = match self {
            Self::Etag(_) => ETAG,
            Self::LastModified(_) => LAST_MODIFIED,
        };
        response
            .headers()
            .get(name)
            .is_none_or(|value| value.as_bytes() == self.value().as_bytes())
    }
}

fn content_range(response: &Response) -> Result<(u64, u64, u64)> {
    let value = response
        .headers()
        .get(CONTENT_RANGE)
        .context("服务器未返回 Content-Range")?
        .to_str()?
        .strip_prefix("bytes ")
        .context("无效的 Content-Range 单位")?;
    let (span, total) = value.split_once('/').context("无效的 Content-Range")?;
    let (start, end) = span.split_once('-').context("无效的字节区间")?;
    let (start, end, total) = (start.parse()?, end.parse()?, total.parse()?);
    ensure!(start <= end && end < total, "字节区间超出文件范围");
    Ok((start, end, total))
}

fn check_encoding(response: &Response) -> Result<()> {
    ensure!(
        response
            .headers()
            .get(CONTENT_ENCODING)
            .is_none_or(|value| value == "identity"),
        "服务器返回了非 identity 编码"
    );
    Ok(())
}

fn segment_bounds(length: u64, segments: u16, index: u16) -> (u64, u64) {
    let count = u64::from(segments);
    let index = u64::from(index);
    let base = length / count;
    let extra = length % count;
    let start = index * base + index.min(extra);
    let size = base + u64::from(index < extra);
    (start, start + (size - 1))
}

fn part_path(state_dir: &Path, index: u16) -> PathBuf {
    state_dir.join(format!("{index}.part"))
}

fn download_part(
    client: &Client,
    download: &Download,
    state_dir: &Path,
    index: u16,
    progress: &Progress<'_>,
) -> Result<()> {
    let (start, end) = segment_bounds(download.length, download.segments, index);
    let path = part_path(state_dir, index);
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    let saved = file.seek(SeekFrom::End(0))?;
    let size = end - start + 1;
    ensure!(saved <= size, "本地分段文件长度无效");
    if saved == size {
        return Ok(());
    }

    let offset = start + saved;
    let mut request = client
        .get(&download.url)
        .header(ACCEPT_ENCODING, "identity")
        .header(RANGE, format!("bytes={offset}-{end}"));
    if let Some(validator) = &download.validator {
        request = request.header(IF_RANGE, validator.value());
    }

    let mut response = request.send()?.error_for_status()?;
    ensure!(
        response.status() == StatusCode::PARTIAL_CONTENT,
        "服务器未返回请求的分段，远程文件或 Range 支持可能已变更"
    );
    ensure!(
        response.url().as_str() == download.resolved_url,
        "下载地址已变更"
    );
    ensure!(
        download
            .validator
            .as_ref()
            .is_none_or(|validator| validator.matches(&response)),
        "远程文件已变更"
    );
    check_encoding(&response)?;
    ensure!(
        content_range(&response)? == (offset, end, download.length),
        "服务器返回的字节区间与请求不一致"
    );

    let remaining = size - saved;
    ensure!(
        response
            .content_length()
            .is_none_or(|length| length == remaining),
        "服务器返回的分段长度与请求不一致"
    );
    let copied = progress.copy(&mut (&mut response).take(remaining), &mut file)?;
    ensure!(copied == remaining, "连接提前结束，已保留下载进度");
    match response.read(&mut [0]) {
        Ok(0) => {}
        result => {
            file.set_len(saved)?;
            result?;
            bail!("服务器返回的分段超过预期长度");
        }
    }
    file.sync_data()?;
    Ok(())
}

fn download_parts(
    client: &Client,
    download: &Download,
    state_dir: &Path,
    label: &str,
) -> Result<()> {
    let mut saved_bytes = 0;
    for index in 0..download.segments {
        let (start, end) = segment_bounds(download.length, download.segments, index);
        match fs::metadata(part_path(state_dir, index)) {
            Ok(metadata) => {
                ensure!(metadata.len() <= end - start + 1, "本地分段文件长度无效");
                saved_bytes += metadata.len();
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let progress = Progress::new(label, Some(download.length), saved_bytes);
    thread::scope(|scope| {
        let mut workers = Vec::new();
        let progress = &progress;
        for index in 0..download.segments {
            let worker = thread::Builder::new().spawn_scoped(scope, move || {
                download_part(client, download, state_dir, index, progress)
                    .with_context(|| format!("第 {} 段下载失败", index + 1))
            });
            workers.push(worker?);
        }
        let mut result = Ok(());
        for worker in workers {
            let outcome = worker
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("下载线程异常退出")));
            if result.is_ok() {
                result = outcome;
            }
        }
        result
    })
}

fn publish(temp: NamedTempFile, output: &Path) -> Result<()> {
    temp.as_file().sync_all()?;
    temp.persist_noclobber(output)
        .with_context(|| format!("无法保存到 {}", output.display()))?;
    Ok(())
}

fn stream_full(mut response: Response, output: &Path, parent: &Path, label: &str) -> Result<()> {
    check_encoding(&response)?;
    let expected = response.content_length();
    let mut temp = NamedTempFile::new_in(parent)?;
    let copied = Progress::new(label, expected, 0).copy(&mut response, temp.as_file_mut())?;
    ensure!(expected.is_none_or(|size| size == copied), "连接提前结束");
    publish(temp, output)
}

fn download_file(url: Url, output: &Path, connections: u16, label: &str) -> Result<()> {
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "只支持 HTTP 和 HTTPS"
    );
    ensure!(
        !output.try_exists()?,
        "目标文件已存在：{}",
        output.display()
    );
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut state_name = output
        .file_name()
        .context("请输入有效的输出文件名")?
        .to_os_string();
    state_name.push(".dfast");
    let state_dir = parent.join(state_name);

    let client = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()?;
    let probe = client
        .get(url.clone())
        .header(ACCEPT_ENCODING, "identity")
        .header(RANGE, "bytes=0-0")
        .send()
        .context("无法访问下载地址")?;
    if probe.status() == StatusCode::OK {
        ensure!(
            !state_dir.try_exists()?,
            "服务器当前不支持 Range，已有分段已保留在 {}",
            state_dir.display()
        );
        eprintln!("服务器不支持 Range，使用单连接下载");
        return stream_full(probe, output, parent, label);
    }
    if probe.status() == StatusCode::RANGE_NOT_SATISFIABLE
        && probe
            .headers()
            .get(CONTENT_RANGE)
            .is_some_and(|value| value == "bytes */0")
    {
        ensure!(
            !state_dir.try_exists()?,
            "远程文件现为空文件，已有分段已保留在 {}",
            state_dir.display()
        );
        drop(Progress::new(label, Some(0), 0));
        return publish(NamedTempFile::new_in(parent)?, output);
    }

    let probe = probe.error_for_status()?;
    ensure!(
        probe.status() == StatusCode::PARTIAL_CONTENT,
        "未收到有效的下载响应"
    );
    check_encoding(&probe)?;
    let (start, end, length) = content_range(&probe)?;
    ensure!((start, end) == (0, 0), "服务器返回的探测区间不正确");
    let download = Download {
        url: url.to_string(),
        resolved_url: probe.url().to_string(),
        length,
        segments: u64::from(connections).min(length) as u16,
        validator: Validator::from_response(&probe),
    };
    drop(probe);

    match fs::create_dir(&state_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let lock_path = state_dir.join("lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    lock.try_lock()
        .context("另一个进程正在下载到同一目标路径")?;
    ensure!(
        !output.try_exists()?,
        "目标文件已存在：{}",
        output.display()
    );

    let manifest = state_dir.join("download.json");
    if manifest.try_exists()? {
        let previous: Download = serde_json::from_reader(File::open(&manifest)?)?;
        ensure!(
            previous == download,
            "下载地址、远程文件或分段数已变化。断点保留在 {}，可换一个输出文件名重新下载",
            state_dir.display()
        );
        if download.validator.is_none() {
            eprintln!("服务器未提供强 ETag 或 Last-Modified，按地址和长度匹配断点");
        }
    } else {
        ensure!(
            fs::read_dir(&state_dir)?
                .all(|entry| entry.is_ok_and(|entry| entry.file_name() == "lock")),
            "下载目录中存在没有进度记录的文件：{}",
            state_dir.display()
        );
        let temp = NamedTempFile::new_in(parent)?;
        serde_json::to_writer(temp.as_file(), &download)?;
        publish(temp, &manifest)?;
    }

    eprintln!(
        "下载 {} 字节，使用 {} 段",
        download.length, download.segments
    );
    download_parts(&client, &download, &state_dir, label)
        .with_context(|| format!("请重新执行原命令继续下载，断点位于 {}", state_dir.display()))?;

    eprintln!("正在合并 {}", output.display());
    let mut merged = NamedTempFile::new_in(parent)?;
    for index in 0..download.segments {
        let (start, end) = segment_bounds(download.length, download.segments, index);
        let mut part = File::open(part_path(&state_dir, index))?;
        ensure!(
            io::copy(&mut part, merged.as_file_mut())? == end - start + 1,
            "合并时发现分段长度不正确"
        );
    }
    publish(merged, output)?;

    let cleanup = (|| -> io::Result<()> {
        for index in 0..download.segments {
            fs::remove_file(part_path(&state_dir, index))?;
        }
        fs::remove_file(manifest)?;
        fs::remove_file(lock_path)?;
        fs::remove_dir(state_dir)
    })();
    if let Err(error) = cleanup {
        eprintln!("下载已完成，无法清理临时目录：{error}");
    }
    drop(lock);
    Ok(())
}

fn main() -> std::process::ExitCode {
    let args = Args::parse();
    let total = args.urls.len();
    if total != args.names.len() {
        eprintln!("错误：每个下载地址都需要一个对应的 -n 输出路径");
        return std::process::ExitCode::FAILURE;
    }

    let mut completed = 0;
    for (index, (url, output)) in args.urls.into_iter().zip(args.names).enumerate() {
        let label = format!("[{}/{}]", index + 1, total);
        eprintln!(
            "{label} 下载 {}（已完成 {completed}/{total}）",
            output.display()
        );
        match download_file(url, &output, args.connections, &label) {
            Ok(()) => {
                completed += 1;
                println!(
                    "已保存到 {}（已完成 {completed}/{total}）",
                    output.display()
                );
            }
            Err(error) => eprintln!("{label} {} 下载失败：{error:#}", output.display()),
        }
    }
    if completed == total {
        std::process::ExitCode::SUCCESS
    } else {
        eprintln!(
            "已完成 {completed}/{total} 个文件，失败 {} 个",
            total - completed
        );
        std::process::ExitCode::FAILURE
    }
}

use crate::util::to_wide;
use anyhow::{anyhow, Result};
use std::fs::File;
use std::io::Write;
use std::path::Path;
use windows::core::PCWSTR;
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetTimeouts, URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_QUERY_CONTENT_LENGTH,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

/// Zero-dependency native Windows HTTPS GET client via OS `winhttp.dll`.
/// Automatically respects Windows system proxy & TLS root store with 0 KB binary overhead,
/// while bypassing WPAD/system proxy for loopback (`127.0.0.1` / `localhost`).
pub fn http_get_text(url: &str, bearer_token: Option<&str>) -> Result<String> {
    let extra = bearer_token
        .map(|t| format!("Authorization: Bearer {}\r\n", sanitize_header_val(t)))
        .unwrap_or_default();
    http_get_with_headers(url, &extra, 8_000)
}

pub fn http_get_text_timeout(url: &str, bearer_token: Option<&str>, timeout_ms: i32) -> Result<String> {
    let extra = bearer_token
        .map(|t| format!("Authorization: Bearer {}\r\n", sanitize_header_val(t)))
        .unwrap_or_default();
    http_get_with_headers(url, &extra, timeout_ms)
}

/// Direct-connection variant for public media catalogs whose hosts may be blocked by a stale
/// system proxy. Callers should use it only for explicitly trusted HTTPS endpoints.
pub fn http_get_text_timeout_direct(
    url: &str,
    bearer_token: Option<&str>,
    timeout_ms: i32,
) -> Result<String> {
    let extra = bearer_token
        .map(|t| format!("Authorization: Bearer {}\r\n", sanitize_header_val(t)))
        .unwrap_or_default();
    http_get_with_headers_mode(url, &extra, timeout_ms, true)
}

fn sanitize_header_val(s: &str) -> String {
    s.chars().filter(|&c| c != '\r' && c != '\n' && c != '\0').collect()
}

pub fn http_get_with_headers(url: &str, extra_headers: &str, timeout_ms: i32) -> Result<String> {
    http_get_with_headers_mode(url, extra_headers, timeout_ms, false)
}

fn http_get_with_headers_mode(
    url: &str,
    extra_headers: &str,
    timeout_ms: i32,
    direct: bool,
) -> Result<String> {
    let mut body = Vec::new();
    let status = http_stream_get_mode(
        url,
        extra_headers,
        timeout_ms,
        2 * 1024 * 1024,
        direct,
        |chunk| {
            body.extend_from_slice(chunk);
            Ok(())
        },
    )?;
    if !(200..300).contains(&status) {
        return Err(anyhow!("HTTP {status}"));
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Stream to a sibling file so a failed transfer never removes an existing download.
pub fn http_download_to_file(
    url: &str,
    dest: &Path,
    extra_headers: &str,
    timeout_ms: i32,
) -> Result<u64> {
    http_download_to_file_mode(url, dest, extra_headers, timeout_ms, false)
}

pub fn http_download_to_file_direct(
    url: &str,
    dest: &Path,
    extra_headers: &str,
    timeout_ms: i32,
) -> Result<u64> {
    http_download_to_file_mode(url, dest, extra_headers, timeout_ms, true)
}

fn http_download_to_file_mode(
    url: &str,
    dest: &Path,
    extra_headers: &str,
    timeout_ms: i32,
    direct: bool,
) -> Result<u64> {
    write_download(dest, |file| {
        let mut total = 0u64;
        let status = http_stream_get_mode(
            url,
            extra_headers,
            timeout_ms,
            256 * 1024 * 1024,
            direct,
            |chunk| {
                file.write_all(chunk)?;
                total += chunk.len() as u64;
                Ok(())
            },
        )?;
        if !(200..300).contains(&status) || total == 0 {
            return Err(anyhow!("下载失败 HTTP {status}（{total} 字节）"));
        }
        Ok(total)
    })
}

fn write_download(dest: &Path, write: impl FnOnce(&mut File) -> Result<u64>) -> Result<u64> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_extension(format!("part.{}", std::process::id()));
    let result = (|| {
        let mut file = File::create(&tmp)?;
        let total = write(&mut file)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, dest)?;
        Ok(total)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

#[test]
fn disk_full_during_transfer_keeps_old_file_and_allows_retry() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("macdesk-disk-full-{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let dest = dir.join("package.zip");
    std::fs::write(&dest, b"previous")?;
    let failed = write_download(&dest, |file| {
        file.write_all(b"incomplete")?;
        Err(std::io::Error::from_raw_os_error(112).into())
    });
    assert_eq!(failed.unwrap_err().downcast_ref::<std::io::Error>().unwrap().raw_os_error(), Some(112));
    assert_eq!(std::fs::read(&dest)?, b"previous");
    assert_eq!(std::fs::read_dir(&dir)?.count(), 1);
    write_download(&dest, |file| {
        file.write_all(b"complete")?;
        Ok(8)
    })?;
    assert_eq!(std::fs::read(&dest)?, b"complete");
    std::fs::remove_file(dest)?;
    std::fs::remove_dir(dir)?;
    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().trim_matches(|c| c == '[' || c == ']');
    h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1"
}

fn http_stream_get_mode<F>(
    url: &str,
    extra_headers: &str,
    timeout_ms: i32,
    max_bytes: usize,
    direct: bool,
    mut on_chunk: F,
) -> Result<u32>
where
    F: FnMut(&[u8]) -> Result<()>,
{
    let w_url = to_wide(url);
    let mut host_buf = vec![0u16; 256];
    let mut path_buf = vec![0u16; 4096];
    let mut comps = URL_COMPONENTS {
        dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
        lpszHostName: windows::core::PWSTR(host_buf.as_mut_ptr()),
        dwHostNameLength: host_buf.len() as u32,
        lpszUrlPath: windows::core::PWSTR(path_buf.as_mut_ptr()),
        dwUrlPathLength: path_buf.len() as u32,
        ..Default::default()
    };

    unsafe {
        WinHttpCrackUrl(&w_url[..w_url.len() - 1], 0, &mut comps)
            .map_err(|e| anyhow!("URL 解析失败: {e}"))?;

        let host = String::from_utf16_lossy(&host_buf[..comps.dwHostNameLength as usize]);
        let path = String::from_utf16_lossy(&path_buf[..comps.dwUrlPathLength as usize]);
        let is_https = comps.nScheme
            == windows::Win32::Networking::WinHttp::WINHTTP_INTERNET_SCHEME(2);
        let access_type = if direct || is_loopback_host(&host) {
            WINHTTP_ACCESS_TYPE_NO_PROXY
        } else {
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
        };

        let ua = to_wide("MacDesk-Native/1.5 (Windows; PureRust)");
        let h_session = WinHttpOpen(
            PCWSTR(ua.as_ptr()),
            access_type,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if h_session.is_null() {
            return Err(anyhow!("WinHttpOpen failed"));
        }
        let _ = WinHttpSetTimeouts(h_session, timeout_ms, timeout_ms, timeout_ms, timeout_ms);

        let w_host = to_wide(&host);
        let h_conn = WinHttpConnect(h_session, PCWSTR(w_host.as_ptr()), comps.nPort, 0);
        if h_conn.is_null() {
            let _ = WinHttpCloseHandle(h_session);
            return Err(anyhow!("WinHttpConnect failed"));
        }

        let w_verb = to_wide("GET");
        let w_path = to_wide(if path.is_empty() { "/" } else { &path });
        let flags = if is_https {
            WINHTTP_FLAG_SECURE
        } else {
            windows::Win32::Networking::WinHttp::WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let h_req = WinHttpOpenRequest(
            h_conn,
            PCWSTR(w_verb.as_ptr()),
            PCWSTR(w_path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        );
        if h_req.is_null() {
            let _ = WinHttpCloseHandle(h_conn);
            let _ = WinHttpCloseHandle(h_session);
            return Err(anyhow!("WinHttpOpenRequest failed"));
        }

        let headers_wide = if extra_headers.is_empty() {
            None
        } else {
            Some(to_wide(extra_headers))
        };
        let send_ok = if let Some(ref hw) = headers_wide {
            WinHttpSendRequest(h_req, Some(&hw[..hw.len() - 1]), None, 0, 0, 0).is_ok()
        } else {
            WinHttpSendRequest(h_req, None, None, 0, 0, 0).is_ok()
        };

        let mut status_code = 0u32;
        let mut expected_len: Option<u64> = None;
        let mut total_read: usize = 0;
        let mut stream_err: Option<anyhow::Error> = None;

        if send_ok && WinHttpReceiveResponse(h_req, std::ptr::null_mut()).is_ok() {
            let mut sz = std::mem::size_of::<u32>() as u32;
            let _ = WinHttpQueryHeaders(
                h_req,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status_code as *mut u32 as *mut _),
                &mut sz,
                std::ptr::null_mut(),
            );
            let mut clen = 0u32;
            let mut csz = std::mem::size_of::<u32>() as u32;
            if WinHttpQueryHeaders(
                h_req,
                WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut clen as *mut u32 as *mut _),
                &mut csz,
                std::ptr::null_mut(),
            )
            .is_ok()
                && clen > 0
            {
                expected_len = Some(clen as u64);
            }

            let mut chunk = vec![0u8; 65536];
            loop {
                let mut avail = 0u32;
                if let Err(e) = WinHttpQueryDataAvailable(h_req, &mut avail) {
                    stream_err = Some(anyhow!("网络读取中断: {e}"));
                    break;
                }
                if avail == 0 {
                    break;
                }
                let to_read = (avail as usize).min(chunk.len());
                let mut read = 0u32;
                if let Err(e) = WinHttpReadData(
                    h_req,
                    chunk.as_mut_ptr() as *mut _,
                    to_read as u32,
                    &mut read,
                ) {
                    stream_err = Some(anyhow!("网络下载流中断: {e}"));
                    break;
                }
                if read == 0 {
                    break;
                }
                total_read += read as usize;
                if total_read > max_bytes {
                    stream_err = Some(anyhow!("响应体超过安全上限 ({max_bytes} bytes)"));
                    break;
                }
                if let Err(e) = on_chunk(&chunk[..read as usize]) {
                    stream_err = Some(e);
                    break;
                }
            }
        }

        let _ = WinHttpCloseHandle(h_req);
        let _ = WinHttpCloseHandle(h_conn);
        let _ = WinHttpCloseHandle(h_session);

        if let Some(e) = stream_err {
            return Err(e);
        }
        if !send_ok || status_code == 0 {
            return Err(anyhow!("连接失败或超时，可尝试切换国内镜像加速后重试"));
        }
        if (200..300).contains(&status_code)
            && let Some(exp) = expected_len
            && total_read as u64 != exp
        {
            return Err(anyhow!("下载不完整: 预期 {exp} 字节，实收 {total_read} 字节"));
        }
        Ok(status_code)
    }
}

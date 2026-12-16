// Tra cứu thông tin doanh nghiệp / hộ kinh doanh theo mã số thuế.
//
// masothue.com đã bật Cloudflare Turnstile cho `/Ajax/Search` (không gọi trực
// tiếp từ backend được nữa), nên tra cứu đi qua chuỗi nhà cung cấp dự phòng:
// 1. VietQR API (`api.vietqr.io/v2/business/{mst}`) — JSON nhanh, không captcha.
// 2. doanhnghiep.biz — trang chi tiết `/{mst}` + tìm kiếm `/tim-kiem/?timkiem=`.
// 3. infocom.vn — tìm kiếm `/search?q=` + trang chi tiết.
// 4. thongtindoanhnghiep.co — API JSON dự phòng cuối (có thể chậm).
// Parser masothue vẫn giữ để mở URL chi tiết masothue cũ nếu người dùng có sẵn.

use crate::helpers::require_role;
use crate::models::AppState;
use regex::Regex;
use reqwest::cookie::Jar;
use reqwest::StatusCode;
use serde::Serialize;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tauri::State;

const MASOTHUE_BASE: &str = "https://masothue.com";
const DOANHNGHIEP_BASE: &str = "https://doanhnghiep.biz";
const INFOCOM_BASE: &str = "https://infocom.vn";
const VIETQR_BASE: &str = "https://api.vietqr.io/v2/business";
const THONGTIN_BASE: &str = "https://thongtindoanhnghiep.co/api/company";
const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/152.0.0.0 Safari/537.36";

#[derive(Serialize, Clone, Default, Debug)]
pub(crate) struct TaxInfo {
    pub name: Option<String>,
    pub tax_code: Option<String>,
    pub address: Option<String>,
    pub representative: Option<String>,
    pub status: Option<String>,
    pub phone: Option<String>,
    pub company_type: Option<String>,
    pub managed_by: Option<String>,
    pub issued_on: Option<String>,
    pub international_name: Option<String>,
    pub short_name: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub(crate) struct TaxResultItem {
    pub mst: String,
    pub name: String,
    pub url: String,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
// Enum chỉ qua biên JSON (kích thước variant không đáng kể ở runtime).
#[allow(clippy::large_enum_variant)]
pub(crate) enum LookupOutcome {
    Single { info: TaxInfo },
    Multiple { results: Vec<TaxResultItem> },
    NotFound { message: String },
}

// ─── HTTP helpers ───

fn build_client() -> Result<reqwest::Client, String> {
    let jar = Jar::default();
    let base_url: reqwest::Url = MASOTHUE_BASE
        .parse::<reqwest::Url>()
        .map_err(|e| e.to_string())?;
    // Cookie trang chủ masothue set — chỉ có tác dụng khi tải trang chi tiết cũ.
    jar.add_cookie_str("hm=1; Path=/; Domain=.masothue.com", &base_url);
    jar.add_cookie_str("res=1366x768; Path=/; Domain=.masothue.com", &base_url);
    jar.add_cookie_str("c_code_name=VN; Path=/; Domain=.masothue.com", &base_url);
    reqwest::Client::builder()
        .user_agent(UA)
        .cookie_provider(Arc::new(jar))
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())
}

/// Tải HTML có timeout riêng; 404 trả `Ok(None)`, lỗi mạng/HTTP trả `Err`.
async fn fetch_page(
    client: &reqwest::Client,
    url: &str,
    timeout_secs: u64,
) -> Result<Option<String>, String> {
    let resp = client
        .get(url)
        .timeout(Duration::from_secs(timeout_secs))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    let html = resp.text().await.map_err(|e| e.to_string())?;
    if html.contains("<title>Just a moment...</title>")
        || html.contains("Attention Required! | Cloudflare")
    {
        return Err("bị Cloudflare chặn".into());
    }
    Ok(Some(html))
}

fn urlenc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

// ─── Chuẩn hóa dữ liệu vào ───

/// Bỏ khoảng trắng/dấu chấm nếu người dùng nhập MST; giữ nguyên nếu là tên DN.
fn normalize_query(raw: &str) -> String {
    let t = raw.trim();
    if t.chars()
        .all(|c| c.is_ascii_digit() || c == '-' || c.is_whitespace() || c == '.')
    {
        t.chars()
            .filter(|c| c.is_ascii_digit() || *c == '-')
            .collect()
    } else {
        t.to_string()
    }
}

fn is_mst_like(s: &str) -> bool {
    let digits = s.chars().filter(|c| c.is_ascii_digit()).count();
    (10..=14).contains(&digits)
        && s.chars().all(|c| c.is_ascii_digit() || c == '-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

fn mst_from_path_segment(seg: &str) -> Option<String> {
    let re = Regex::new(r"^(\d{13}|\d{12}|\d{10}(?:-\d{3})?)(?:-|$)").ok()?;
    re.captures(seg).map(|c| c[1].to_string())
}

fn mst_from_infocom_href(href: &str) -> Option<String> {
    let re = Regex::new(r"-(\d{10,13}(?:-\d{3})?)(?:-\d{10,13})?\.html$").ok()?;
    re.captures(href).map(|c| c[1].to_string())
}

/// Rút MST từ URL chi tiết (doanhnghiep.biz, infocom.vn, masothue...) để fallback.
fn mst_from_url(url: &str) -> Option<String> {
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    let path = match after_scheme.find('/') {
        Some(i) => &after_scheme[i..],
        None => after_scheme,
    };
    if let Some(mst) = mst_from_infocom_href(path) {
        return Some(mst);
    }
    let first_seg = path
        .trim_start_matches('/')
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    if let Some(mst) = mst_from_path_segment(first_seg) {
        return Some(mst);
    }
    path.split('/').find_map(mst_from_path_segment)
}

// ─── Parse HTML/JSON dùng chung ───

fn clean_text(s: &str) -> String {
    let re_tag = Regex::new(r"<[^>]+>").unwrap();
    let re_ws = Regex::new(r"\s+").unwrap();
    let t = re_ws
        .replace_all(&re_tag.replace_all(s, " "), " ")
        .to_string();
    let t = t.trim().to_string();
    t.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#160;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

/// Lấy giá trị cell kế bên label trong bảng `<td>Label</td><td>Value</td>`.
fn label_value(html: &str, label: &str) -> Option<String> {
    let pat = format!(
        r"(?s){}\s*</td>\s*<td[^>]*>(.*?)</td>",
        regex::escape(label)
    );
    let re = Regex::new(&pat).ok()?;
    let caps = re.captures(html)?;
    let v = clean_text(&caps[1]);
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// Lấy nội dung thẻ có thuộc tính `itemprop` (ví dụ `<td itemprop="taxID">…</td>`).
fn itemprop_value(html: &str, tag: &str, prop: &str) -> Option<String> {
    let pat = format!(
        r#"(?s)<{tag}[^>]*itemprop=["']{}["'][^>]*>(.*?)</{tag}>"#,
        regex::escape(prop)
    );
    let re = Regex::new(&pat).ok()?;
    let caps = re.captures(html)?;
    let v = clean_text(&caps[1]);
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

fn itemprop_cell(html: &str, prop: &str) -> Option<String> {
    itemprop_value(html, "td", prop)
        .or_else(|| itemprop_value(html, "th", prop))
        .or_else(|| itemprop_value(html, "span", prop))
}

fn field_str(v: &serde_json::Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn merge_tax_info(base: Option<TaxInfo>, extra: TaxInfo) -> TaxInfo {
    let Some(mut b) = base else {
        return extra;
    };
    b.name = b.name.or(extra.name);
    b.tax_code = b.tax_code.or(extra.tax_code);
    b.address = b.address.or(extra.address);
    b.representative = b.representative.or(extra.representative);
    b.status = b.status.or(extra.status);
    b.phone = b.phone.or(extra.phone);
    b.company_type = b.company_type.or(extra.company_type);
    b.managed_by = b.managed_by.or(extra.managed_by);
    b.issued_on = b.issued_on.or(extra.issued_on);
    b.international_name = b.international_name.or(extra.international_name);
    b.short_name = b.short_name.or(extra.short_name);
    b
}

// ─── Nhà cung cấp 1: VietQR API ───

fn parse_vietqr_json(v: &serde_json::Value, mst: &str) -> Option<TaxInfo> {
    if v.get("code").and_then(|c| c.as_str()) != Some("00") {
        return None;
    }
    let d = v.get("data")?;
    if !d.is_object() {
        return None;
    }
    let name = field_str(d, &["name"])?;
    Some(TaxInfo {
        name: Some(name),
        tax_code: field_str(d, &["id"]).or_else(|| Some(mst.to_string())),
        address: field_str(d, &["address"]),
        status: field_str(d, &["status"]),
        international_name: field_str(d, &["internationalName"]),
        short_name: field_str(d, &["shortName"]),
        ..Default::default()
    })
}

async fn fetch_vietqr(client: &reqwest::Client, mst: &str) -> Result<Option<TaxInfo>, String> {
    let url = format!("{VIETQR_BASE}/{}", urlenc(mst));
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .map_err(|e| format!("VietQR: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| format!("VietQR: {e}"))?;
    if !status.is_success() {
        return Err(format!("VietQR HTTP {status}"));
    }
    let v: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("VietQR JSON: {e}"))?;
    Ok(parse_vietqr_json(&v, mst))
}

// ─── Nhà cung cấp 2: doanhnghiep.biz ───

fn parse_doanhnghiep_detail(html: &str) -> Option<TaxInfo> {
    let tax_code = itemprop_cell(html, "taxID")?;
    let name = itemprop_cell(html, "name")
        .or_else(|| {
            let re = Regex::new(r"(?s)<h5[^>]*>\s*\d[\d-]*\s*-\s*(.*?)</h5>").ok()?;
            re.captures(html).map(|c| clean_text(&c[1]))
        })
        .filter(|n| !n.is_empty());
    let representative = itemprop_value(html, "span", "Owner")
        .or_else(|| label_value(html, "Người đại diện"))
        .map(|v| v.split("Ngoài ra").next().unwrap_or(&v).trim().to_string())
        .filter(|v| !v.is_empty());
    Some(TaxInfo {
        name,
        tax_code: Some(tax_code),
        address: itemprop_cell(html, "address").or_else(|| label_value(html, "Địa chỉ")),
        representative,
        status: itemprop_cell(html, "Status").or_else(|| label_value(html, "Tình trạng")),
        phone: itemprop_cell(html, "Phone").or_else(|| label_value(html, "Điện thoại")),
        company_type: itemprop_cell(html, "BusinessClass")
            .or_else(|| label_value(html, "Loại hình DN")),
        managed_by: label_value(html, "Quản lý bởi"),
        issued_on: itemprop_cell(html, "StartDate")
            .or_else(|| label_value(html, "Ngày hoạt động"))
            .or_else(|| itemprop_cell(html, "IncorporatedDate"))
            .or_else(|| label_value(html, "Ngày cấp")),
        international_name: label_value(html, "Tên quốc tế"),
        short_name: itemprop_cell(html, "alternateName")
            .or_else(|| label_value(html, "Tên giao dịch"))
            .or_else(|| label_value(html, "Tên viết tắt")),
    })
}

async fn fetch_doanhnghiep_page(
    client: &reqwest::Client,
    url: &str,
) -> Result<Option<TaxInfo>, String> {
    let Some(html) = fetch_page(client, url, 10)
        .await
        .map_err(|e| format!("doanhnghiep.biz: {e}"))?
    else {
        return Ok(None);
    };
    Ok(parse_doanhnghiep_detail(&html))
}

fn parse_doanhnghiep_listing(html: &str) -> Vec<TaxResultItem> {
    let re_item = Regex::new(r#"(?s)<h6>\s*<a\s+href="([^"]+)"[^>]*>(.*?)</a>"#).unwrap();
    let re_mst = Regex::new(r#"(?s)Mã số thuế:\s*<a[^>]*>([^<]+)</a>"#).unwrap();
    let re_next = Regex::new(r"(?s)<h6>").unwrap();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in re_item.captures_iter(html) {
        let full = item.get(0).unwrap();
        let href = item.get(1).unwrap().as_str();
        let name = clean_text(item.get(2).unwrap().as_str());
        let rest = &html[full.end()..];
        let tail_end = re_next.find(rest).map(|m| m.start()).unwrap_or(rest.len());
        let tail = &rest[..tail_end];
        let mst = re_mst
            .captures(tail)
            .map(|c| clean_text(&c[1]))
            .or_else(|| {
                href.trim_start_matches('/')
                    .split(['/', '?', '#'])
                    .next()
                    .and_then(mst_from_path_segment)
            });
        let Some(mst) = mst.filter(|s| !s.is_empty()) else {
            continue;
        };
        if name.is_empty() || !seen.insert(href.to_string()) {
            continue;
        }
        let url = if href.starts_with("http") {
            href.to_string()
        } else {
            format!("{DOANHNGHIEP_BASE}{href}")
        };
        out.push(TaxResultItem { mst, name, url });
    }
    out
}

async fn search_doanhnghiep(
    client: &reqwest::Client,
    query: &str,
) -> Result<Vec<TaxResultItem>, String> {
    let url = format!("{DOANHNGHIEP_BASE}/tim-kiem/?timkiem={}", urlenc(query));
    let Some(html) = fetch_page(client, &url, 10)
        .await
        .map_err(|e| format!("doanhnghiep.biz: {e}"))?
    else {
        return Ok(Vec::new());
    };
    Ok(parse_doanhnghiep_listing(&html))
}

// ─── Nhà cung cấp 3: infocom.vn ───

fn infocom_org_json(html: &str) -> Option<serde_json::Value> {
    fn is_org(v: &serde_json::Value) -> bool {
        let by_type = v.get("@type").and_then(|t| t.as_str()) == Some("Organization");
        (by_type || v.get("taxID").is_some()) && v.get("name").is_some()
    }
    fn find(v: &serde_json::Value) -> Option<serde_json::Value> {
        match v {
            serde_json::Value::Array(items) => items.iter().find_map(find),
            serde_json::Value::Object(_) if is_org(v) => Some(v.clone()),
            _ => None,
        }
    }
    let re =
        Regex::new(r#"(?s)<script[^>]*type="application/ld\+json"[^>]*>(.*?)</script>"#).ok()?;
    for cap in re.captures_iter(html) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&cap[1]) {
            if let Some(org) = find(&v) {
                return Some(org);
            }
        }
    }
    None
}

fn format_iso_date(s: &str) -> String {
    let p: Vec<&str> = s.split('-').collect();
    if p.len() == 3 {
        format!("{}/{}/{}", p[2], p[1], p[0])
    } else {
        s.to_string()
    }
}

fn parse_infocom_detail(html: &str) -> Option<TaxInfo> {
    let org = infocom_org_json(html)?;
    let name = field_str(&org, &["name"]).or_else(|| {
        let re = Regex::new(r"(?s)<h1[^>]*>(.*?)</h1>").ok()?;
        let n = clean_text(&re.captures(html)?[1]);
        (!n.is_empty()).then_some(n)
    })?;
    let tax_code = field_str(&org, &["taxID"])
        .or_else(|| {
            org.get("identifier")
                .and_then(|id| field_str(id, &["value"]))
        })
        .or_else(|| {
            let re = Regex::new(r"MST:\s*(\d[\d-]{8,})").ok()?;
            re.captures(html).map(|c| c[1].to_string())
        });
    let address = org
        .get("address")
        .and_then(|a| field_str(a, &["streetAddress"]));
    let issued_on = label_value(html, "Ngày thành lập")
        .or_else(|| field_str(&org, &["foundingDate"]).map(|d| format_iso_date(&d)));
    Some(TaxInfo {
        name: Some(name),
        tax_code,
        address,
        representative: label_value(html, "Đại diện pháp luật")
            .or_else(|| label_value(html, "Người đại diện")),
        status: label_value(html, "Tình trạng hoạt động")
            .or_else(|| label_value(html, "Tình trạng")),
        phone: label_value(html, "Điện thoại"),
        company_type: label_value(html, "Loại hình pháp lý")
            .or_else(|| label_value(html, "Loại hình DN")),
        managed_by: None,
        issued_on,
        international_name: label_value(html, "Tên quốc tế"),
        short_name: label_value(html, "Tên viết tắt"),
    })
}

fn parse_infocom_listing(html: &str) -> Vec<TaxResultItem> {
    let re_a = Regex::new(r#"(?s)<h2[^>]*>\s*<a\b([^>]*)>(.*?)</a>"#).unwrap();
    let re_title = Regex::new(r#"title="([^"]*)""#).unwrap();
    let re_href = Regex::new(r#"href="([^"]*)""#).unwrap();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for cap in re_a.captures_iter(html) {
        let attrs = &cap[1];
        let Some(m) = re_href.captures(attrs) else {
            continue;
        };
        let href = m[1].to_string();
        let Some(mst) = mst_from_infocom_href(&href) else {
            continue;
        };
        let name = re_title
            .captures(attrs)
            .map(|c| clean_text(&c[1]))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| clean_text(&cap[2]));
        if name.is_empty() || !seen.insert(href.clone()) {
            continue;
        }
        let url = if href.starts_with("http") {
            href
        } else {
            format!("{INFOCOM_BASE}{href}")
        };
        out.push(TaxResultItem { mst, name, url });
    }
    out
}

async fn search_infocom(
    client: &reqwest::Client,
    query: &str,
) -> Result<Vec<TaxResultItem>, String> {
    let url = format!("{INFOCOM_BASE}/search?q={}", urlenc(query));
    let Some(html) = fetch_page(client, &url, 10)
        .await
        .map_err(|e| format!("infocom.vn: {e}"))?
    else {
        return Ok(Vec::new());
    };
    Ok(parse_infocom_listing(&html))
}

async fn lookup_infocom_by_mst(
    client: &reqwest::Client,
    mst: &str,
) -> Result<Option<TaxInfo>, String> {
    let items = search_infocom(client, mst).await?;
    let Some(item) = items.iter().find(|it| it.mst.eq_ignore_ascii_case(mst)) else {
        return Ok(None);
    };
    let Some(html) = fetch_page(client, &item.url, 10)
        .await
        .map_err(|e| format!("infocom.vn: {e}"))?
    else {
        return Ok(None);
    };
    Ok(parse_infocom_detail(&html))
}

// ─── Nhà cung cấp 4: thongtindoanhnghiep.co ───

fn parse_thongtin_json(v: &serde_json::Value, mst: &str) -> Option<TaxInfo> {
    if !v.is_object() {
        return None;
    }
    let name = field_str(v, &["Title", "TenDoanhNghiep", "Name", "name"])?;
    Some(TaxInfo {
        name: Some(name),
        tax_code: field_str(v, &["MaSoThue", "TaxCode", "MST"]).or_else(|| Some(mst.to_string())),
        address: field_str(v, &["DiaChiCongTy", "Address", "DiaChi", "address"])
            .or_else(|| field_str(v, &["TinhThanhTitle"])),
        representative: field_str(
            v,
            &["NguoiDaiDien", "Representative", "GiamDoc", "Director"],
        ),
        status: field_str(v, &["TinhTrang", "Status", "TrangThai"]),
        phone: field_str(
            v,
            &[
                "NoiDangKyQuanLy_DienThoai",
                "Phone",
                "DienThoai",
                "DienThoaiCongTy",
            ],
        ),
        company_type: field_str(
            v,
            &[
                "LoaiHinhHoatDong",
                "BusinessType",
                "BusinessCategory",
                "LoaiHinh",
            ],
        ),
        managed_by: field_str(v, &["NoiDangKyQuanLy_Ten", "QuanLyBoi"]),
        issued_on: field_str(
            v,
            &["NgayHoatDong", "RegistrationDate", "NgayDangKy", "NgayCap"],
        ),
        international_name: field_str(v, &["TenQuocTe"]),
        short_name: field_str(v, &["TenVietTat", "TenGiaoDich"]),
    })
}

async fn fetch_thongtin(client: &reqwest::Client, mst: &str) -> Result<Option<TaxInfo>, String> {
    let url = format!("{THONGTIN_BASE}/{}", urlenc(mst));
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| format!("thongtindoanhnghiep.co: {e}"))?;
    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(format!("thongtindoanhnghiep.co HTTP {status}"));
    }
    let v: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("thongtindoanhnghiep.co JSON: {e}"))?;
    Ok(parse_thongtin_json(&v, mst))
}

// ─── Parse masothue (chỉ còn dùng cho URL chi tiết cũ) ───

/// Tên hộ/doanh nghiệp từ `<h1>MST - TÊN</h1>`, fallback từ slug URL.
fn parse_name(html: &str, url: &str) -> String {
    let re = Regex::new(r"(?s)<h1[^>]*>\s*\d{9,13}\s*-\s*(.*?)</h1>").unwrap();
    if let Some(c) = re.captures(html) {
        let n = clean_text(&c[1]);
        if !n.is_empty() {
            return n;
        }
    }
    url.split('/')
        .next_back()
        .map(|s| {
            s.split('-')
                .skip(1)
                .collect::<Vec<_>>()
                .join(" ")
                .to_uppercase()
        })
        .unwrap_or_default()
}

fn parse_detail(html: &str, url: &str) -> TaxInfo {
    let re_rep = Regex::new(r#"<span itemprop='name'>(?:[^<]*<a[^>]*>)?([^<]+)"#).unwrap();
    let representative = re_rep
        .captures(html)
        .map(|c| clean_text(&c[1]))
        .or_else(|| {
            label_value(html, "Người đại diện")
                .map(|v| v.split("Ngoài ra").next().unwrap_or(&v).trim().to_string())
        });
    TaxInfo {
        name: Some(parse_name(html, url)),
        tax_code: label_value(html, "Mã số thuế"),
        address: label_value(html, "Địa chỉ Thuế").or_else(|| label_value(html, "Địa chỉ")),
        representative,
        status: label_value(html, "Tình trạng"),
        phone: label_value(html, "Điện thoại"),
        company_type: label_value(html, "Loại hình DN"),
        managed_by: label_value(html, "Quản lý bởi"),
        issued_on: label_value(html, "Ngày hoạt động"),
        international_name: label_value(html, "Tên quốc tế"),
        short_name: label_value(html, "Tên viết tắt"),
    }
}

// ─── Luồng tra cứu ───

async fn lookup_keyword(client: &reqwest::Client, query: &str) -> Result<LookupOutcome, String> {
    let mut results: Vec<TaxResultItem> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut had_definitive_none = false;

    match search_doanhnghiep(client, query).await {
        Ok(items) if !items.is_empty() => results.extend(items),
        Ok(_) => had_definitive_none = true,
        Err(e) => errors.push(e),
    }
    if results.is_empty() {
        match search_infocom(client, query).await {
            Ok(items) if !items.is_empty() => results.extend(items),
            Ok(_) => had_definitive_none = true,
            Err(e) => errors.push(e),
        }
    }
    if !results.is_empty() {
        return Ok(LookupOutcome::Multiple { results });
    }
    if !had_definitive_none && !errors.is_empty() {
        return Err(format!(
            "Không kết nối được dịch vụ tra cứu ({}).",
            errors.join("; ")
        ));
    }
    Ok(LookupOutcome::NotFound {
        message: format!("Không tìm thấy kết quả cho \"{query}\"."),
    })
}

async fn lookup_core(client: &reqwest::Client, raw: &str) -> Result<LookupOutcome, String> {
    let query = normalize_query(raw);
    if query.is_empty() {
        return Ok(LookupOutcome::NotFound {
            message: "Vui lòng nhập mã số thuế.".into(),
        });
    }
    if !is_mst_like(&query) {
        return lookup_keyword(client, &query).await;
    }

    // Gọi song song VietQR + doanhnghiep.biz để giảm độ trễ và bù trường còn thiếu.
    let doanhnghiep_url = format!("{DOANHNGHIEP_BASE}/{}", urlenc(&query));
    let (vietqr, doanhnghiep) = tokio::join!(
        fetch_vietqr(client, &query),
        fetch_doanhnghiep_page(client, &doanhnghiep_url),
    );

    let mut merged: Option<TaxInfo> = None;
    let mut errors: Vec<String> = Vec::new();
    let mut had_definitive_none = false;

    for res in [doanhnghiep, vietqr] {
        match res {
            Ok(Some(info)) => merged = Some(merge_tax_info(merged, info)),
            Ok(None) => had_definitive_none = true,
            Err(e) => errors.push(e),
        }
    }
    if let Some(info) = merged {
        return Ok(LookupOutcome::Single { info });
    }

    // Dự phòng: tra theo MST trên infocom.vn (tìm kiếm rồi tải trang chi tiết).
    match lookup_infocom_by_mst(client, &query).await {
        Ok(Some(info)) => return Ok(LookupOutcome::Single { info }),
        Ok(None) => had_definitive_none = true,
        Err(e) => errors.push(e),
    }

    // Dự phòng cuối: API JSON thongtindoanhnghiep.co (timeout ngắn).
    match fetch_thongtin(client, &query).await {
        Ok(Some(info)) => return Ok(LookupOutcome::Single { info }),
        Ok(None) => had_definitive_none = true,
        Err(e) => errors.push(e),
    }

    if !had_definitive_none && !errors.is_empty() {
        return Err(format!(
            "Không kết nối được dịch vụ tra cứu MST ({}).",
            errors.join("; ")
        ));
    }
    Ok(LookupOutcome::NotFound {
        message: format!("Không tìm thấy thông tin cho mã số thuế {query}."),
    })
}

async fn detail_from_url(client: &reqwest::Client, raw: &str) -> Result<TaxInfo, String> {
    if !raw.starts_with("http") && !raw.starts_with('/') {
        return match lookup_core(client, raw).await? {
            LookupOutcome::Single { info } => Ok(info),
            _ => Err("Không tìm thấy thông tin chi tiết.".into()),
        };
    }
    let target = if raw.starts_with("http") {
        raw.to_string()
    } else {
        format!("{MASOTHUE_BASE}{raw}")
    };

    let fetched: Result<Option<TaxInfo>, String> = if target.contains("doanhnghiep.biz") {
        match fetch_page(client, &target, 12).await {
            Ok(Some(html)) => Ok(parse_doanhnghiep_detail(&html)),
            Ok(None) => Ok(None),
            Err(e) => Err(format!("doanhnghiep.biz: {e}")),
        }
    } else if target.contains("infocom.vn") {
        match fetch_page(client, &target, 12).await {
            Ok(Some(html)) => Ok(parse_infocom_detail(&html)),
            Ok(None) => Ok(None),
            Err(e) => Err(format!("infocom.vn: {e}")),
        }
    } else {
        // masothue hoặc host khác: tải HTML và parse theo markup masothue.
        match fetch_page(client, &target, 12).await {
            Ok(Some(html)) => Ok(Some(parse_detail(&html, &target))),
            Ok(None) => Ok(None),
            Err(e) => Err(format!("masothue.com: {e}")),
        }
    };

    let mut last_err: Option<String> = None;
    match fetched {
        Ok(Some(info)) if info.name.is_some() || info.tax_code.is_some() => return Ok(info),
        Ok(_) => {}
        Err(e) => last_err = Some(e),
    }

    // Trang chi tiết lỗi/đổi cấu trúc → rút MST từ URL rồi tra lại theo chuỗi.
    if let Some(mst) = mst_from_url(&target) {
        match lookup_core(client, &mst).await {
            Ok(LookupOutcome::Single { info }) => return Ok(info),
            Ok(_) => {}
            Err(e) => last_err = Some(e),
        }
    }
    Err(match last_err {
        Some(e) => format!("Không lấy được thông tin chi tiết: {e}"),
        None => "Không lấy được thông tin chi tiết từ liên kết đã chọn.".into(),
    })
}

// ─── Commands ───

/// Tra cứu theo mã số thuế (hoặc tên DN) → 1 kết quả (Single), nhiều kết quả
/// (Multiple) hoặc không tìm thấy (NotFound). Trả về JSON chuỗi (convention app).
#[tauri::command]
pub(crate) async fn lookup_tax_code(
    state: State<'_, AppState>,
    mst: String,
) -> Result<String, String> {
    require_role(&state, &["admin", "ketoan", "kho"]).await?;
    let mst = mst.trim().to_string();
    if mst.is_empty() {
        return Ok(json_outcome(LookupOutcome::NotFound {
            message: "Vui lòng nhập mã số thuế.".into(),
        }));
    }
    let client = build_client()?;
    let outcome = lookup_core(&client, &mst).await?;
    Ok(json_outcome(outcome))
}

/// Lấy chi tiết từ URL kết quả tra cứu (doanhnghiep.biz / infocom.vn / masothue).
#[tauri::command]
pub(crate) async fn lookup_tax_detail(
    state: State<'_, AppState>,
    url: String,
) -> Result<String, String> {
    require_role(&state, &["admin", "ketoan", "kho"]).await?;
    let url = url.trim().to_string();
    if url.is_empty() {
        return Err("Thiếu liên kết chi tiết.".into());
    }
    let client = build_client()?;
    let info = detail_from_url(&client, &url).await?;
    Ok(serde_json::to_string(&info).unwrap_or_default())
}

fn json_outcome(o: LookupOutcome) -> String {
    serde_json::to_string(&o).unwrap_or_default()
}

// ─── Tests ───

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clean_text() {
        assert_eq!(
            clean_text("<span class='copy'>036186003184</span>"),
            "036186003184"
        );
        assert_eq!(
            clean_text("<a href='x'>Đang&amp;hoạt động</a> <br />ok"),
            "Đang&hoạt động ok"
        );
    }

    #[test]
    fn test_label_value() {
        let html = "<table class=\"table-taxinfo\">
            <tr><td><i class='fa fa-hashtag'></i> Mã số thuế</td>
            <td itemprop='taxID'><span class='copy'>036186003184</span></td></tr>
            <tr><td><i class='fa fa-map-marker'></i> Địa chỉ Thuế</td>
            <td itemprop='address'><span class='copy' id='tax-address-html'>Thửa đất số 187, Quốc lộ 10, Phường Nam Định, Tỉnh Ninh Bình, Việt Nam</span></td></tr>
        </table>";
        assert_eq!(label_value(html, "Mã số thuế").unwrap(), "036186003184");
        assert_eq!(
            label_value(html, "Địa chỉ Thuế").unwrap(),
            "Thửa đất số 187, Quốc lộ 10, Phường Nam Định, Tỉnh Ninh Bình, Việt Nam"
        );
    }

    #[test]
    fn test_parse_name() {
        let html = "<h1>036186003184 - HỘ KINH DOANH HOTEL 19</h1>";
        assert_eq!(
            parse_name(
                html,
                "https://masothue.com/036186003184-ho-kinh-doanh-hotel-19"
            ),
            "HỘ KINH DOANH HOTEL 19"
        );
    }

    #[test]
    fn test_normalize_and_is_mst_like() {
        assert_eq!(normalize_query("  0100 109.106  "), "0100109106");
        assert_eq!(normalize_query("Công ty MISA"), "Công ty MISA");
        assert!(is_mst_like("0100109106"));
        assert!(is_mst_like("0100109106-001"));
        assert!(is_mst_like("036186003184"));
        assert!(!is_mst_like("0100109106-c"));
        assert!(!is_mst_like("123"));
    }

    #[test]
    fn test_mst_from_urls() {
        assert_eq!(
            mst_from_url("https://doanhnghiep.biz/0100109106").as_deref(),
            Some("0100109106")
        );
        assert_eq!(
            mst_from_url("https://doanhnghiep.biz/1501091095-001-hop-tac-xa").as_deref(),
            Some("1501091095-001")
        );
        assert_eq!(
            mst_from_url(
                "https://infocom.vn/cong-ty-tnhh-dien-tu-samsung-vina-0100109106-0100109106.html"
            )
            .as_deref(),
            Some("0100109106")
        );
        assert_eq!(
            mst_from_url("https://thongtindoanhnghiep.co/api/company/0101243150").as_deref(),
            Some("0101243150")
        );
        assert_eq!(
            mst_from_url("https://masothue.com/036186003184-ho-kinh-doanh-hotel-19").as_deref(),
            Some("036186003184")
        );
    }

    #[test]
    fn test_parse_vietqr_json() {
        let ok = serde_json::json!({
            "code": "00",
            "desc": "Success",
            "data": {
                "id": "0101243150",
                "name": "CÔNG TY CỔ PHẦN MISA",
                "internationalName": "MISA JOINT STOCK COMPANY",
                "shortName": "MISA JSC",
                "address": "Tầng 9, Tòa Nhà Technosoft, Phường Cầu Giấy, Hà Nội",
                "status": "NNT đang hoạt động"
            }
        });
        let info = parse_vietqr_json(&ok, "0101243150").unwrap();
        assert_eq!(info.name.as_deref(), Some("CÔNG TY CỔ PHẦN MISA"));
        assert_eq!(info.tax_code.as_deref(), Some("0101243150"));
        assert_eq!(info.short_name.as_deref(), Some("MISA JSC"));
        assert_eq!(info.status.as_deref(), Some("NNT đang hoạt động"));

        let not_found = serde_json::json!({
            "code": "51",
            "desc": "Tax not found - Mã số thuế không tồn tại",
            "data": null
        });
        assert!(parse_vietqr_json(&not_found, "9999999999").is_none());
        let rate_limit = serde_json::json!({"message": "Too many requests"});
        assert!(parse_vietqr_json(&rate_limit, "0101243150").is_none());
    }

    #[test]
    fn test_merge_tax_info() {
        let base = TaxInfo {
            name: Some("DN A".into()),
            tax_code: Some("0100109106".into()),
            address: Some("Hà Nội".into()),
            ..Default::default()
        };
        let extra = TaxInfo {
            name: Some("Tên khác".into()),
            address: Some("Địa chỉ khác".into()),
            international_name: Some("A JSC".into()),
            short_name: Some("A".into()),
            ..Default::default()
        };
        let merged = merge_tax_info(Some(base), extra);
        assert_eq!(merged.name.as_deref(), Some("DN A"));
        assert_eq!(merged.address.as_deref(), Some("Hà Nội"));
        assert_eq!(merged.international_name.as_deref(), Some("A JSC"));
        assert_eq!(merged.short_name.as_deref(), Some("A"));
        let only_extra = merge_tax_info(None, merged.clone());
        assert_eq!(only_extra.name, merged.name);
    }

    #[test]
    fn test_parse_doanhnghiep_detail() {
        let html = r#"
            <h5>0101243150 - CÔNG TY CỔ PHẦN MISA</h5>
            <table class="company-table">
                <thead><tr><th colspan="2" itemprop="name">CÔNG TY CỔ PHẦN MISA</th></tr></thead>
                <tbody>
                <tr><td>Tên giao dịch</td><td itemprop="alternateName">MISA JSC</td></tr>
                <tr><td>Số ĐKKD/MST</td><td itemprop="taxID">0101243150</td></tr>
                <tr><td>Ngày cấp</td><td itemprop="IncorporatedDate">22/04/2002</td></tr>
                <tr><td>Ngày hoạt động</td><td itemprop="StartDate">01/06/2002</td></tr>
                <tr><td>Tình trạng</td><td itemprop="Status"> Đang Hoạt Động </td></tr>
                <tr><td>Địa chỉ</td><td itemprop="address">Tầng 9, Tòa Nhà Technosoft, Hà Nội</td></tr>
                <tr itemprop="Owner"><td>Người đại diện</td><td>
                    <span itemprop="Owner"><a href="/nguoi-dai-dien/?name=A">Lữ Thành Long</a></span>
                    <div><p>Ngoài ra Lữ Thành Long còn đại diện các công ty khác:</p></div>
                </td></tr>
                <tr><td>Điện thoại</td><td itemprop="Phone">0437959595</td></tr>
                <tr><td>Loại hình DN</td><td itemprop="BusinessClass">Công Ty Cổ Phần</td></tr>
                </tbody>
            </table>"#;
        let info = parse_doanhnghiep_detail(html).unwrap();
        assert_eq!(info.name.as_deref(), Some("CÔNG TY CỔ PHẦN MISA"));
        assert_eq!(info.tax_code.as_deref(), Some("0101243150"));
        assert_eq!(info.representative.as_deref(), Some("Lữ Thành Long"));
        assert_eq!(info.issued_on.as_deref(), Some("01/06/2002"));
        assert_eq!(info.phone.as_deref(), Some("0437959595"));
        assert_eq!(info.short_name.as_deref(), Some("MISA JSC"));
        assert_eq!(info.company_type.as_deref(), Some("Công Ty Cổ Phần"));
        assert!(!info.representative.unwrap().contains("Ngoài ra"));
    }

    #[test]
    fn test_parse_doanhnghiep_not_found() {
        let html = "<title>Tra cứu thông tin Doanh nghiệp</title><body>CÔNG TY KHÁC</body>";
        assert!(parse_doanhnghiep_detail(html).is_none());
    }

    #[test]
    fn test_parse_doanhnghiep_listing() {
        let html = r#"
        <div>
            <h6><a href="/0400587833-cong-ty-tnhh-misa"
                   title="Tra cứu đăng ký kinh doanh CÔNG TY TNHH MISA">CÔNG TY TNHH MISA</a></h6>
            <i class="fa fa-hashtag"></i> Số ĐKKD/Mã số thuế: <a
                    href="/0400587833-cong-ty-tnhh-misa"
                    title="Tra cứu Số ĐKKD/MST 0400587833">0400587833</a><br>
        </div>
        <div>
            <h6><a href="/1501091095-001-hop-tac-xa"
                   title="Tra cứu đăng ký kinh doanh HTX">HỢP TÁC XÃ NÔNG NGHIỆP</a></h6>
            <i class="fa fa-hashtag"></i> Số ĐKKD/Mã số thuế: <a
                    href="/1501091095-001-hop-tac-xa">1501091095-001</a><br>
        </div>"#;
        let items = parse_doanhnghiep_listing(html);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].mst, "0400587833");
        assert_eq!(items[0].name, "CÔNG TY TNHH MISA");
        assert_eq!(
            items[0].url,
            "https://doanhnghiep.biz/0400587833-cong-ty-tnhh-misa"
        );
        assert_eq!(items[1].mst, "1501091095-001");
    }

    #[test]
    fn test_parse_infocom_detail() {
        let html = r#"
        <html><head>
        <title>CÔNG TY TNHH ĐIỆN TỬ SAMSUNG VINA - MST: 0100109106 | Infocom B2B</title>
        <script type="application/ld+json">[{"@context":"https://schema.org","@type":"Organization","name":"CÔNG TY TNHH ĐIỆN TỬ SAMSUNG VINA","taxID":"0100109106","foundingDate":"2006-01-25","address":{"@type":"PostalAddress","streetAddress":"Lô D26 Khu đô thị mới Cầu Giấy, Hà Nội"}}]</script>
        </head><body>
        <h1>CÔNG TY TNHH ĐIỆN TỬ SAMSUNG VINA</h1>
        <table><tbody>
        <tr><td>Tên quốc tế</td><td>SAMSUNG VINA ELECTRONICS CO.,LTD</td></tr>
        <tr><td>Tên viết tắt</td><td>SAVINA</td></tr>
        <tr><td>Đại diện pháp luật</td><td>LEE CHUNG LYONG</td></tr>
        <tr><td>Ngày thành lập</td><td>25/1/2006</td></tr>
        <tr><td>Tình trạng hoạt động</td><td>Đang hoạt động</td></tr>
        <tr><td>Loại hình pháp lý</td><td>Công ty trách nhiệm hữu hạn ngoài NN</td></tr>
        </tbody></table></body></html>"#;
        let info = parse_infocom_detail(html).unwrap();
        assert_eq!(
            info.name.as_deref(),
            Some("CÔNG TY TNHH ĐIỆN TỬ SAMSUNG VINA")
        );
        assert_eq!(info.tax_code.as_deref(), Some("0100109106"));
        assert_eq!(
            info.address.as_deref(),
            Some("Lô D26 Khu đô thị mới Cầu Giấy, Hà Nội")
        );
        assert_eq!(info.representative.as_deref(), Some("LEE CHUNG LYONG"));
        assert_eq!(
            info.international_name.as_deref(),
            Some("SAMSUNG VINA ELECTRONICS CO.,LTD")
        );
        assert_eq!(info.short_name.as_deref(), Some("SAVINA"));
        assert_eq!(info.issued_on.as_deref(), Some("25/1/2006"));
        assert_eq!(info.status.as_deref(), Some("Đang hoạt động"));
        assert_eq!(
            info.company_type.as_deref(),
            Some("Công ty trách nhiệm hữu hạn ngoài NN")
        );

        assert!(parse_infocom_detail("<html><body>Không tìm thấy</body></html>").is_none());
    }

    #[test]
    fn test_parse_infocom_listing() {
        let html = r#"
        <h2 class="x"><a title="CÔNG TY TNHH XNK MISA" class="y" href="/cong-ty-tnhh-xnk-misa-0319618697.html"><span>1</span><span>CÔNG TY TNHH XNK MISA</span></a></h2>
        <h2><a title="CÔNG TY TNHH MISA &amp; CO" href="/cong-ty-tnhh-misa-0100109106-0100109106.html">CÔNG TY TNHH MISA</a></h2>"#;
        let items = parse_infocom_listing(html);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].mst, "0319618697");
        assert_eq!(
            items[0].url,
            "https://infocom.vn/cong-ty-tnhh-xnk-misa-0319618697.html"
        );
        assert_eq!(items[1].mst, "0100109106");
        assert_eq!(items[1].name, "CÔNG TY TNHH MISA & CO");
    }

    #[test]
    fn test_parse_thongtin_json() {
        let v = serde_json::json!({
            "ID": 123,
            "Title": "CÔNG TY TNHH ABC",
            "DiaChiCongTy": "12 Nguyễn Huệ, Hà Nội",
            "NoiDangKyQuanLy_DienThoai": "0241234567",
            "LoaiHinhHoatDong": "Công ty TNHH",
            "NgayHoatDong": "01/02/2010"
        });
        let info = parse_thongtin_json(&v, "0100109106").unwrap();
        assert_eq!(info.name.as_deref(), Some("CÔNG TY TNHH ABC"));
        assert_eq!(info.tax_code.as_deref(), Some("0100109106"));
        assert_eq!(info.address.as_deref(), Some("12 Nguyễn Huệ, Hà Nội"));
        assert_eq!(info.phone.as_deref(), Some("0241234567"));
        assert_eq!(info.company_type.as_deref(), Some("Công ty TNHH"));
        assert_eq!(info.issued_on.as_deref(), Some("01/02/2010"));
        assert!(parse_thongtin_json(&serde_json::json!({"Message": "Not found"}), "1").is_none());
    }
}

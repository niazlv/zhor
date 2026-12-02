//! (0.9) Память под локальную модель (llama.cpp на NPU).
//!
//! Модель держит ~7,7 ГБ закреплённой памяти (dma-buf), которая не уходит в своп. Остальным приложениям
//! остаётся меньше гигабайта, и HyperOS (UMMS в system_server) начинает выбивать всё подряд: его цель —
//! свободно (MemFree) ≥ 0,24 ГБ, а при высоком давлении памяти (PSI) он убивает и службы, и то, что на экране.
//!
//! Что делает Жор:
//! - `free`: «освободи N МБ, не трогая защищённых» — сперва выталкивает память фоновых приложений в zram
//!   (`process_madvise(MADV_PAGEOUT)`, приложение живо, при возврате подкачает), и только если всё ещё
//!   не хватает — убивает наименее важные: кэш (adj ≥ 900), потом службы B (800), потом прошлое (700).
//! - Пока модель загружена (сеанс): следит за MemAvailable и PSI, дожимает фон в zram, а если на экране
//!   тяжёлое приложение и памяти критически мало — пишет «pause zhor» в канал посредника модели (FIFO `llm_ctl`),
//!   чтобы тот выгрузил модель, и «resume zhor», когда приложение уйдёт.
//! - `exits`: вылеты приложений из `dumpsys activity exit-info` с причинами UMMS (umms_pressure, umms_selfcheck…)
//!   и lmkd (LOW_MEMORY) — что выбивалось, пока модель была в памяти.
//!
//! Защищены всегда: системные пакеты Жора (роли, клавиатура, SystemUI…), его группа «Важное», список `protect`
//! из настроек, приложение на экране и вообще всё, что не приложение (uid < 10000): демоны, chroot-окружения,
//! сама модель.

use crate::util;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const WSF: &str = "/proc/sys/vm/watermark_scale_factor";
const MB: f64 = 1024.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MemCfg {
    /// следить за моделью (сеанс: водяной знак, дожим фона, пауза)
    pub on: bool,
    /// имена процессов модели (comm)
    pub llm_procs: Vec<String>,
    /// защищённые пакеты (во всех пространствах) — вдобавок к системным
    pub protect: Vec<String>,
    /// watermark_scale_factor, пока модель загружена (0 — не трогать, по умолчанию). Поднимать вредно: цель UMMS —
    /// max(high watermark, ~0,24 ГБ) свободной памяти, и с водяным знаком растёт и она (замер 02.12: wsf 150 → цель 465 МБ)
    pub wsf: u32,
    /// держать совсем свободной (MemFree) не меньше, МБ (0 — не держать, по умолчанию): UMMS убивает, пока MemFree
    /// ниже max(high watermark, ~0,24 ГБ), а ядро держит свободными только ~150 МБ. Жор раз в 100 мс проверяет и
    /// догоняет до keep_to_mb глобальным освобождением ядра Xiaomi (/sys/kernel/mi_reclaim/event).
    /// Опыт 02.12 с Mellum 64k: с хранителем UMMS убивал 17–41 процесс в минуту, без него — 8–9 (вычищенный кэш
    /// файлов приложения тут же подкачивают обратно), поэтому выключено
    pub keep_free_mb: u64,
    pub keep_to_mb: u64,
    /// MemAvailable ниже — дожимать фон в zram, МБ
    pub low_mb: u64,
    /// MemAvailable ниже 5 с подряд при тяжёлом приложении на экране — попросить llmd выгрузить модель, МБ
    pub crit_mb: u64,
    /// приложение на экране «тяжёлое», если его память (RSS + своп) больше, МБ
    pub heavy_mb: u64,
    /// можно просить llmd выгружать модель
    pub pause: bool,
    /// канал посредника модели (FIFO): «pause zhor» / «resume zhor»; пусто — не просить
    pub llm_ctl: String,
    /// при подготовке можно убивать фоновые (кэш, потом службы B) незащищённые — только если после zram всё ещё
    /// меньше need_mb. Убивать лишнее вредно: в момент загрузки UMMS всё равно убивает кэш, и если чужого кэша
    /// не осталось, первыми жертвами становятся защищённые, лежащие в кэше
    pub kill: bool,
    /// сколько MemAvailable нужно перед загрузкой модели (`zhord mem free` без числа), МБ
    pub need_mb: u64,
}

impl Default for MemCfg {
    fn default() -> Self {
        MemCfg {
            on: true,
            llm_procs: vec!["llama-server".into()],
            protect: DEFAULT_PROTECT.iter().map(|s| s.to_string()).collect(),
            wsf: 0,
            keep_free_mb: 0,
            keep_to_mb: 480,
            low_mb: 900,
            crit_mb: 450,
            heavy_mb: 700,
            pause: true,
            llm_ctl: String::new(),
            kill: true,
            need_mb: 5_000,
        }
    }
}

/// Рабочий стол и SystemUI; свои приложения — в настройках или в группе «Важное».
pub const DEFAULT_PROTECT: &[&str] = &["com.miui.home", "com.android.systemui"];

impl MemCfg {
    fn path(dir: &Path) -> PathBuf {
        dir.join("mem.json")
    }
    pub fn load(dir: &Path) -> Self {
        std::fs::read_to_string(Self::path(dir)).ok().and_then(|s| serde_json::from_str::<MemCfg>(&s).ok()).unwrap_or_default().clamped()
    }
    pub fn save(&self, dir: &Path) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let tmp = dir.join("mem.json.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(tmp, Self::path(dir));
            }
        }
    }
    pub fn clamped(mut self) -> Self {
        if self.wsf != 0 {
            self.wsf = self.wsf.clamp(10, 1000);
        }
        self.low_mb = self.low_mb.clamp(200, 8_000);
        if self.keep_free_mb != 0 {
            self.keep_free_mb = self.keep_free_mb.clamp(100, 2_000);
        }
        self.keep_to_mb = self.keep_to_mb.clamp(self.keep_free_mb + 32, 3_000);
        self.crit_mb = self.crit_mb.clamp(100, 4_000);
        self.heavy_mb = self.heavy_mb.clamp(100, 8_000);
        self.need_mb = self.need_mb.clamp(500, 16_000);
        self.protect.retain(|p| valid_pkg(p));
        self.protect.sort();
        self.protect.dedup();
        self.llm_procs.retain(|p| !p.is_empty() && p.len() <= 15 && !p.contains('/'));
        if self.llm_procs.is_empty() {
            self.llm_procs.push("llama-server".into());
        }
        if !self.llm_ctl.is_empty() && !self.llm_ctl.starts_with('/') {
            self.llm_ctl.clear();
        }
        self
    }
    fn merged(&self, set: &Value) -> Self {
        let mut v = serde_json::to_value(self).unwrap_or(Value::Null);
        if let (Some(o), Some(s)) = (v.as_object_mut(), set.as_object()) {
            for (k, x) in s {
                if o.contains_key(k) {
                    o.insert(k.clone(), x.clone());
                }
            }
        }
        serde_json::from_value::<MemCfg>(v).unwrap_or_else(|_| self.clone()).clamped()
    }
}

fn valid_pkg(p: &str) -> bool {
    !p.is_empty() && p.len() <= 200 && p.contains('.') && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
}

// ───────────────────────────── состояние памяти ─────────────────────────────

/// Память телефона сейчас.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Now {
    pub t: i64,
    pub total_mb: u64,
    pub free_mb: u64,
    pub avail_mb: u64,
    pub swap_total_mb: u64,
    pub swap_used_mb: u64,
    /// сколько физической памяти занимает zram и сколько в нём лежит несжатого
    pub zram_mb: u64,
    pub zram_orig_mb: u64,
    /// доля времени, когда задачи ждали память (PSI some / full, среднее за 10 с), %
    pub psi_some: f64,
    pub psi_full: f64,
    pub wsf: u32,
}

pub fn now() -> Now {
    let mut n = Now { t: util::real_ms(), ..Default::default() };
    if let Some(t) = util::read_str("/proc/meminfo") {
        let kv = parse_meminfo(&t);
        let g = |k: &str| kv.get(k).copied().unwrap_or(0) / 1024;
        n.total_mb = g("MemTotal");
        n.free_mb = g("MemFree");
        n.avail_mb = g("MemAvailable");
        n.swap_total_mb = g("SwapTotal");
        n.swap_used_mb = n.swap_total_mb.saturating_sub(g("SwapFree"));
    }
    if let Some(t) = util::read_str("/sys/block/zram0/mm_stat") {
        let f: Vec<u64> = t.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        if f.len() >= 3 {
            n.zram_orig_mb = f[0] >> 20;
            n.zram_mb = f[2] >> 20;
        }
    }
    if let Some(t) = util::read_str("/proc/pressure/memory") {
        let (s, f) = parse_psi(&t);
        n.psi_some = s;
        n.psi_full = f;
    }
    n.wsf = util::read_u64(WSF).unwrap_or(0) as u32;
    n
}

fn parse_meminfo(t: &str) -> HashMap<&str, u64> {
    t.lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            Some((k.trim(), v.split_whitespace().next()?.parse().ok()?))
        })
        .collect()
}

/// «some avg10=1.23 …» / «full avg10=…» → (some, full)
fn parse_psi(t: &str) -> (f64, f64) {
    let mut out = (0.0, 0.0);
    for l in t.lines() {
        let v = l.split_whitespace().find_map(|w| w.strip_prefix("avg10=")).and_then(|x| x.parse().ok()).unwrap_or(0.0);
        if l.starts_with("some") {
            out.0 = v;
        } else if l.starts_with("full") {
            out.1 = v;
        }
    }
    out
}

// ───────────────────────────── процессы ─────────────────────────────

#[derive(Debug, Clone)]
pub struct Proc {
    pub pid: u32,
    pub uid: u32,
    pub name: String,
    pub pkg: String,
    pub adj: i32,
    pub rss_kb: u64,
    pub anon_kb: u64,
    pub swap_kb: u64,
}

impl Proc {
    fn isolated(&self) -> bool {
        self.uid % 100_000 >= 90_000
    }
}

fn is_app_uid(uid: u32) -> bool {
    let a = uid % 100_000;
    (10_000..20_000).contains(&a) || a >= 90_000
}

/// Процессы приложений (uid приложений и изолированные). Всё остальное — система, chroot, модель — сюда не попадает
/// и поэтому никогда не трогается.
pub fn scan() -> Vec<Proc> {
    use std::os::unix::fs::MetadataExt;
    let Ok(rd) = std::fs::read_dir("/proc") else { return Vec::new() };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Ok(m) = std::fs::metadata(e.path()) else { continue };
        let uid = m.uid();
        if !is_app_uid(uid) {
            continue;
        }
        let Some(cmd) = std::fs::read(format!("/proc/{pid}/cmdline")).ok() else { continue };
        let name = String::from_utf8_lossy(cmd.split(|&b| b == 0).next().unwrap_or(&[])).into_owned();
        if name.is_empty() {
            continue; // зигота ещё не назвала процесс
        }
        let adj = util::read_str(format!("/proc/{pid}/oom_score_adj")).and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        let (rss_kb, anon_kb, swap_kb) = util::read_str(format!("/proc/{pid}/status")).map(|s| parse_status(&s)).unwrap_or_default();
        let pkg = name.split(':').next().unwrap_or(&name).to_string();
        out.push(Proc { pid, uid, name, pkg, adj, rss_kb, anon_kb, swap_kb });
    }
    out
}

fn parse_status(t: &str) -> (u64, u64, u64) {
    let mut r = (0, 0, 0);
    for l in t.lines() {
        let v = |l: &str| l.split_whitespace().nth(1).and_then(|x| x.parse().ok()).unwrap_or(0);
        if l.starts_with("VmRSS:") {
            r.0 = v(l);
        } else if l.starts_with("RssAnon:") {
            r.1 = v(l);
        } else if l.starts_with("VmSwap:") {
            r.2 = v(l);
        }
    }
    r
}

/// Приложение на экране: процесс приложения с adj 0 (TOP), самый крупный из таких.
pub fn top_app(procs: &[Proc]) -> Option<&Proc> {
    procs.iter().filter(|p| p.adj == 0 && !p.isolated()).max_by_key(|p| p.rss_kb + p.swap_kb)
}

/// Что на экране на самом деле: `topResumedActivity` из `dumpsys activity activities` (~40 мс).
/// По adj не определить: процессы, привязанные к открытому приложению (службы Google и т. п.), тоже получают adj 0.
pub fn top_activity() -> Option<(String, u32)> {
    let t = util::run_cmd("dumpsys", &["activity", "activities"], 5_000)?;
    parse_top_activity(&t)
}

fn parse_top_activity(t: &str) -> Option<(String, u32)> {
    let l = t.lines().find(|l| l.contains("topResumedActivity=") || l.contains("mResumedActivity:"))?;
    // «… ActivityRecord{204099257 u0 dev.example/.MainActivity t6887}»
    let rec = l.split("ActivityRecord{").nth(1)?;
    let mut it = rec.split_whitespace();
    let _hash = it.next()?;
    let user: u32 = it.next()?.strip_prefix('u')?.parse().ok()?;
    let comp = it.next()?;
    Some((comp.split('/').next()?.to_string(), user))
}

/// Куски анонимной памяти процесса из /proc/PID/maps: частные, без файла, читаемые и записываемые.
fn anon_ranges(maps: &str) -> Vec<(u64, u64)> {
    let mut v = Vec::new();
    for l in maps.lines() {
        let mut it = l.split_whitespace();
        let (Some(range), Some(perms), Some(_off), Some(_dev), Some(inode)) = (it.next(), it.next(), it.next(), it.next(), it.next()) else {
            continue;
        };
        let path = it.next().unwrap_or("");
        let p = perms.as_bytes();
        if p.len() < 4 || p[0] != b'r' || p[1] != b'w' || p[3] != b'p' || inode != "0" {
            continue;
        }
        if !(path.is_empty() || path.starts_with("[anon:") || path == "[heap]" || path.starts_with("[stack")) {
            continue;
        }
        let Some((a, b)) = range.split_once('-') else { continue };
        let (Ok(a), Ok(b)) = (u64::from_str_radix(a, 16), u64::from_str_radix(b, 16)) else { continue };
        if b > a {
            v.push((a, b - a));
        }
    }
    v
}

/// Вытолкнуть анонимную память процесса в zram. → сколько КБ ушло (RssAnon до − после).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn pageout(pid: u32) -> Option<u64> {
    const SYS_PIDFD_OPEN: libc::c_long = 434;
    const SYS_PROCESS_MADVISE: libc::c_long = 440;
    const MADV_PAGEOUT: libc::c_int = 21;
    let before = util::read_str(format!("/proc/{pid}/status")).map(|s| parse_status(&s).1)?;
    let ranges = anon_ranges(&util::read_str(format!("/proc/{pid}/maps"))?);
    if ranges.is_empty() {
        return Some(0);
    }
    let fd = unsafe { libc::syscall(SYS_PIDFD_OPEN, pid as libc::c_long, 0 as libc::c_long) } as libc::c_int;
    if fd < 0 {
        return None;
    }
    for chunk in ranges.chunks(512) {
        let iov: Vec<libc::iovec> = chunk.iter().map(|&(a, n)| libc::iovec { iov_base: a as *mut libc::c_void, iov_len: n as usize }).collect();
        let r = unsafe { libc::syscall(SYS_PROCESS_MADVISE, fd as libc::c_long, iov.as_ptr(), iov.len() as libc::c_long, MADV_PAGEOUT as libc::c_long, 0 as libc::c_long) };
        if r < 0 {
            // процесс ушёл или кусок исчез на ходу — остальное не важно
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if e == libc::ESRCH {
                break;
            }
        }
    }
    unsafe { libc::close(fd) };
    let after = util::read_str(format!("/proc/{pid}/status")).map(|s| parse_status(&s).1).unwrap_or(before);
    Some(before.saturating_sub(after))
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub fn pageout(_pid: u32) -> Option<u64> {
    None
}

// ───────────────────────────── модель ─────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Llm {
    pub pid: u32,
    pub name: String,
    /// закреплённая память модели (dma-buf, без повторов), МБ
    pub dmabuf_mb: f64,
    pub rss_mb: f64,
    pub swap_mb: f64,
    /// когда запущен процесс модели (мс, настенное время)
    pub started: i64,
}

/// Найти процесс модели по имени (comm).
pub fn find_llm(names: &[String]) -> Option<u32> {
    let rd = std::fs::read_dir("/proc").ok()?;
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        if let Some(c) = util::read_str(format!("/proc/{pid}/comm")) {
            if names.iter().any(|n| n == c.trim()) {
                return Some(pid);
            }
        }
    }
    None
}

fn alive(pid: u32, names: &[String]) -> bool {
    util::read_str(format!("/proc/{pid}/comm")).map(|c| names.iter().any(|n| n == c.trim())).unwrap_or(false)
}

pub fn llm_info(pid: u32) -> Llm {
    let mut l = Llm { pid, ..Default::default() };
    l.name = util::read_str(format!("/proc/{pid}/comm")).map(|s| s.trim().to_string()).unwrap_or_default();
    if let Some(s) = util::read_str(format!("/proc/{pid}/status")) {
        let (rss, _, swap) = parse_status(&s);
        l.rss_mb = rss as f64 / MB;
        l.swap_mb = swap as f64 / MB;
    }
    // dma-buf: fdinfo с «exp_name:»; один буфер может быть открыт несколькими fd — считаем по ino
    let mut seen = BTreeSet::new();
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(format!("/proc/{pid}/fdinfo")) {
        for e in rd.flatten() {
            let Some(t) = util::read_str(e.path()) else { continue };
            if !t.contains("exp_name:") {
                continue;
            }
            let field = |k: &str| t.lines().find_map(|x| x.strip_prefix(k)).map(|x| x.trim().to_string());
            let size: u64 = field("size:").and_then(|x| x.parse().ok()).unwrap_or(0);
            let ino = field("ino:").unwrap_or_else(|| e.file_name().to_string_lossy().into_owned());
            if seen.insert(ino) {
                total += size;
            }
        }
    }
    l.dmabuf_mb = total as f64 / (1024.0 * 1024.0);
    l.started = proc_start_ms(pid).unwrap_or(0);
    l
}

/// Время старта процесса (мс, настенное): поле 22 /proc/PID/stat в тиках с загрузки.
fn proc_start_ms(pid: u32) -> Option<i64> {
    let s = util::read_str(format!("/proc/{pid}/stat"))?;
    let rest = s.rsplit_once(')')?.1;
    let ticks: u64 = rest.split_whitespace().nth(19)?.parse().ok()?;
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    let boot_ms = util::real_ms() - util::boot_ms() as i64;
    Some(boot_ms + (ticks * 1000 / hz) as i64)
}

// ───────────────────────────── освободить N МБ ─────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Freed {
    pub uid: u32,
    pub name: String,
    /// сколько ушло в zram (несжатое), МБ
    pub mb: f64,
    pub n: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Killed {
    pub t: i64,
    pub uid: u32,
    pub pid: u32,
    pub name: String,
    pub adj: i32,
    /// память процесса (RSS + своп), МБ
    pub mb: f64,
}

/// Кого не трогать, кроме списка из настроек: системные пакеты Жора и его группа «Важное» (пакеты и uid);
/// VPN-клиенты — не убивать.
#[derive(Debug, Clone, Default)]
pub struct Shield {
    pub pkgs: BTreeSet<String>,
    pub uids: BTreeSet<u32>,
    pub no_kill: BTreeSet<String>,
}

impl Shield {
    fn from_daemon(g: &crate::sampler::Daemon) -> Self {
        let keep = g.modes.groups.iter().filter(|x| x.id == crate::modes::KEEP);
        let mut pkgs = g.protect.pkgs.clone();
        let mut uids = BTreeSet::new();
        for k in keep {
            pkgs.extend(k.packages.iter().cloned());
            uids.extend(k.members.iter().copied());
        }
        Shield { pkgs, uids, no_kill: g.protect.vpn.clone() }
    }
}

/// Пакеты, которые сейчас трогать нельзя: системные Жора + из настроек + приложение на экране.
fn protected_set(cfg: &MemCfg, sh: &Shield, procs: &[Proc]) -> BTreeSet<String> {
    let mut s: BTreeSet<String> = sh.pkgs.clone();
    s.extend(cfg.protect.iter().cloned());
    s.insert(crate::watch::APP_PKG.to_string());
    if let Some(t) = top_app(procs) {
        s.insert(t.pkg.clone());
    }
    s
}

fn is_protected(p: &Proc, prot: &BTreeSet<String>, uids: &BTreeSet<u32>) -> bool {
    prot.contains(&p.pkg) || uids.contains(&p.uid) || p.pkg.starts_with("com.android.providers.")
}

/// Освободить память до цели `target_mb` (MemAvailable), не трогая защищённых.
/// Сперва — в zram всё фоновое (adj ≥ 300), затем, если разрешено и всё ещё мало, — убить кэш, службы B, прошлое.
pub fn free(cfg: &MemCfg, sh: &Shield, target_mb: u64, kill: bool) -> Value {
    let t0 = std::time::Instant::now();
    let before = now();
    let procs = scan();
    let prot = protected_set(cfg, sh, &procs);
    let mut cands: Vec<&Proc> = procs.iter().filter(|p| p.adj >= 300 && !is_protected(p, &prot, &sh.uids)).collect();
    // сперва наименее важные, внутри — самые крупные
    cands.sort_by_key(|p| (std::cmp::Reverse(p.adj), std::cmp::Reverse(p.anon_kb)));
    let mut paged: Vec<Freed> = Vec::new();
    let mut zram_kb = 0u64;
    for p in &cands {
        if now().avail_mb >= target_mb {
            break;
        }
        if p.anon_kb < 2_048 {
            continue;
        }
        if let Some(kb) = pageout(p.pid) {
            if kb > 0 {
                zram_kb += kb;
                paged.push(Freed { uid: p.uid, name: p.name.clone(), mb: kb as f64 / MB, n: 1 });
            }
        }
    }
    let mut killed: Vec<Killed> = Vec::new();
    if kill && cfg.kill && now().avail_mb < target_mb {
        // кэш, потом службы B; прошлое приложение (700) — то, чем только что пользовались, — не трогаем
        'tiers: for tier in [900, 800] {
            let mut k: Vec<&Proc> = procs
                .iter()
                .filter(|p| p.adj >= tier && !p.isolated() && !is_protected(p, &prot, &sh.uids) && !sh.no_kill.contains(&p.pkg))
                .filter(|p| !killed.iter().any(|x| x.pid == p.pid))
                .collect();
            k.sort_by_key(|p| std::cmp::Reverse(p.rss_kb + p.swap_kb));
            for p in k {
                if now().avail_mb >= target_mb {
                    break 'tiers;
                }
                // pid мог смениться: убиваем, только если это всё ещё тот же процесс
                let same = util::read_str(format!("/proc/{}/cmdline", p.pid)).map(|c| c.split('\0').next() == Some(p.name.as_str())).unwrap_or(false);
                if !same {
                    continue;
                }
                if unsafe { libc::kill(p.pid as libc::pid_t, libc::SIGKILL) } == 0 {
                    killed.push(Killed { t: util::real_ms(), uid: p.uid, pid: p.pid, name: p.name.clone(), adj: p.adj, mb: (p.rss_kb + p.swap_kb) as f64 / MB });
                    // память возвращается, когда процесс доумрёт
                    std::thread::sleep(std::time::Duration::from_millis(60));
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    let after = now();
    json!({
        "ok": true, "t": before.t, "target_mb": target_mb, "reached": after.avail_mb >= target_mb,
        "before": before, "after": after, "zram_mb": zram_kb as f64 / MB,
        "pageout": paged, "killed": killed, "ms": t0.elapsed().as_millis() as u64,
        "protected": prot,
    })
}

// ───────────────────────────── вылеты (exit-info) ─────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Exit {
    pub t: i64,
    pub pkg: String,
    #[serde(rename = "proc")]
    pub process: String,
    pub user: u32,
    pub uid: u32,
    pub pid: u32,
    /// важность в момент смерти: 100 на экране, 125 служба переднего плана, 200 видно, 300 служба, 400 кэш
    pub imp: u32,
    pub reason: String,
    pub desc: String,
    pub rss_mb: f64,
    /// umms | lmkd | zhor
    pub by: String,
    pub protected: bool,
}

/// Разбор `dumpsys activity exit-info`: только смерти от нехватки памяти (UMMS, lmkd) и убитые Жором (по pid).
pub fn parse_exits(text: &str, since: i64, prot: &BTreeSet<String>, ours: &BTreeSet<u32>) -> Vec<Exit> {
    let mut out = Vec::new();
    let mut pkg = String::new();
    let mut cur: Option<Exit> = None;
    let flush = |e: Option<Exit>, out: &mut Vec<Exit>| {
        if let Some(mut e) = e {
            let umms = e.desc.contains("umms");
            let lmk = e.reason.contains("LOW_MEMORY");
            if e.t >= since && (umms || lmk || ours.contains(&e.pid)) {
                e.by = if ours.contains(&e.pid) { "zhor" } else if umms { "umms" } else { "lmkd" }.into();
                e.protected = prot.contains(&e.pkg) || prot.contains(e.process.split(':').next().unwrap_or(""));
                out.push(e);
            }
        }
    };
    for l in text.lines() {
        let s = l.trim_start();
        if let Some(p) = s.strip_prefix("package: ") {
            pkg = p.trim().to_string();
        } else if let Some(r) = s.strip_prefix("timestamp=") {
            flush(cur.take(), &mut out);
            let mut e = Exit { pkg: pkg.clone(), ..Default::default() };
            let mut it = r.split_whitespace();
            let (d, tm) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
            e.t = parse_local(d, tm).unwrap_or(0);
            for w in it {
                if let Some(v) = w.strip_prefix("pid=") {
                    e.pid = v.parse().unwrap_or(0);
                } else if let Some(v) = w.strip_prefix("realUid=") {
                    e.uid = v.parse().unwrap_or(0);
                } else if let Some(v) = w.strip_prefix("user=") {
                    e.user = v.parse().unwrap_or(0);
                }
            }
            cur = Some(e);
        } else if let Some(e) = cur.as_mut() {
            if let Some(r) = s.strip_prefix("process=") {
                e.process = r.split_whitespace().next().unwrap_or("").to_string();
                if let (Some(a), Some(b)) = (r.find('('), r.find(')')) {
                    if b > a {
                        e.reason = r[a + 1..b].to_string();
                    }
                }
            } else if let Some(r) = s.strip_prefix("importance=") {
                e.imp = r.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
                if let Some(v) = r.split_whitespace().find_map(|w| w.strip_prefix("rss=")) {
                    e.rss_mb = parse_size_mb(v);
                }
            } else if let Some(r) = s.strip_prefix("description=") {
                e.desc = r.trim().chars().take(120).collect();
            }
        }
    }
    flush(cur.take(), &mut out);
    out.sort_by_key(|e| std::cmp::Reverse(e.t));
    out
}

/// «97MB», «1,2GB», «512KB», «0,00» → МБ
fn parse_size_mb(v: &str) -> f64 {
    let v = v.replace(',', ".");
    let (num, mul) = if let Some(x) = v.strip_suffix("GB") {
        (x, 1024.0)
    } else if let Some(x) = v.strip_suffix("MB") {
        (x, 1.0)
    } else if let Some(x) = v.strip_suffix("KB") {
        (x, 1.0 / 1024.0)
    } else {
        (v.as_str(), 1.0 / (1024.0 * 1024.0))
    };
    num.parse::<f64>().map(|x| x * mul).unwrap_or(0.0)
}

/// «2026-12-01» «15:17:39.322» (местное время телефона) → мс с эпохи
fn parse_local(d: &str, t: &str) -> Option<i64> {
    let mut dp = d.split('-').map(|x| x.parse::<i64>());
    let (y, m, dd) = (dp.next()?.ok()?, dp.next()?.ok()?, dp.next()?.ok()?);
    let (hms, ms) = t.split_once('.').unwrap_or((t, "0"));
    let mut tp = hms.split(':').map(|x| x.parse::<i64>());
    let (h, mi, s) = (tp.next()?.ok()?, tp.next()?.ok()?, tp.next()?.ok()?);
    let ms: i64 = ms.get(..3.min(ms.len())).and_then(|x| x.parse().ok()).unwrap_or(0);
    let local = days_from_civil(y, m, dd) * 86_400_000 + ((h * 60 + mi) * 60 + s) * 1000 + ms;
    Some(local - crate::store::local_offset_ms(local))
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ───────────────────────────── сеанс модели ─────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Session {
    pub t0: i64,
    /// конец (0 — модель ещё загружена)
    pub t1: i64,
    pub llm: Llm,
    /// водяной знак: какой был до сеанса, какой держим, сколько раз system_server его сбивал
    pub wsf_from: u32,
    pub wsf: u32,
    pub wsf_fixes: u32,
    pub min_avail_mb: u64,
    pub max_psi: f64,
    /// хранитель свободной памяти: сколько раз догонял, сколько МБ просил у ядра, сколько мс это заняло,
    /// меньше всего MemFree между проверками
    #[serde(default)]
    pub keeps: u32,
    #[serde(default)]
    pub keep_mb: u64,
    #[serde(default)]
    pub keep_ms: u64,
    #[serde(default)]
    pub min_free_mb: u64,
    /// проходы дожима и кого вытолкнули в zram за сеанс
    pub passes: u32,
    pub pageout: Vec<Freed>,
    /// убитые Жором при подготовке к загрузке
    pub killed: Vec<Killed>,
    /// подготовка перед загрузкой: сколько было и стало MemAvailable
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prep: Option<Value>,
    /// итог по вылетам (после конца сеанса): всего, из них защищённых
    pub exits: u32,
    pub exits_protected: u32,
    /// почему закончился: model_exit | paused
    pub end: String,
}

impl Session {
    fn add_pageout(&mut self, uid: u32, name: &str, kb: u64) {
        match self.pageout.iter_mut().find(|f| f.uid == uid && f.name == name) {
            Some(f) => {
                f.mb += kb as f64 / MB;
                f.n += 1;
            }
            None => self.pageout.push(Freed { uid, name: name.to_string(), mb: kb as f64 / MB, n: 1 }),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Paused {
    pub t: i64,
    pub pkg: String,
    pub uid: u32,
    pub app_mb: f64,
    pub avail_mb: u64,
    /// посредник модели принял запрос (канал открылся)
    pub sent: bool,
}

#[derive(Default)]
pub struct MemState {
    pub cfg: MemCfg,
    pub dir: PathBuf,
    pub shield: Shield,
    pub session: Option<Session>,
    pub paused: Option<Paused>,
    pub last_free: Option<Value>,
    pub now: Now,
    pub poke: bool,
    /// pid процессов, которые убил Жор (для подписи в вылетах), с моментом
    pub ours: BTreeMap<u32, i64>,
    exits_cache: Option<(i64, i64, Vec<Exit>)>,
    /// время последнего выталкивания по pid и сколько тогда было RssAnon
    last_po: HashMap<u32, (i64, u64)>,
    last_pass: i64,
    crit_since: i64,
    gone_since: i64,
    /// когда последний раз спрашивали Android, что на экране (на паузе — не чаще раза в 3 с)
    top_at: i64,
}

static MEM: OnceLock<Arc<Mutex<MemState>>> = OnceLock::new();

pub fn state() -> Arc<Mutex<MemState>> {
    MEM.get_or_init(|| Arc::new(Mutex::new(MemState::default()))).clone()
}

fn sessions_path(dir: &Path) -> PathBuf {
    dir.join("mem_sessions.jsonl")
}

fn save_session(dir: &Path, s: &Session) {
    let p = sessions_path(dir);
    let mut lines: Vec<String> = std::fs::read_to_string(&p).map(|t| t.lines().map(str::to_string).collect()).unwrap_or_default();
    if let Ok(l) = serde_json::to_string(s) {
        lines.push(l);
    }
    let keep = lines.len().saturating_sub(50);
    let tmp = dir.join("mem_sessions.jsonl.tmp");
    if std::fs::write(&tmp, lines[keep..].join("\n") + "\n").is_ok() {
        let _ = std::fs::rename(tmp, p);
    }
}

pub fn sessions(dir: &Path, n: usize) -> Vec<Session> {
    let mut v: Vec<Session> = std::fs::read_to_string(sessions_path(dir))
        .map(|t| t.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
        .unwrap_or_default();
    v.reverse();
    v.truncate(n);
    v
}

fn write_wsf(v: u32) -> bool {
    std::fs::write(WSF, v.to_string()).is_ok()
}

/// Значение, которое держит сам Android (его пишет system_server через это свойство).
fn android_wsf() -> u32 {
    util::run_cmd("getprop", &["vendor.watermark_scale_factor"], 3_000).and_then(|s| s.trim().parse().ok()).unwrap_or(45)
}

/// Написать в канал посредника без блокировки (нет читателя — посредник не запущен — ошибка, а не зависание).
/// Канал может лежать в tmpfs chroot-окружения, смонтированной в глобальном пространстве имён; если ядро запущено
/// в другом (su приложения), путь виден только через /proc/<pid посредника>/root.
fn llmd_send(path: &str, line: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    use std::io::Write;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    let try_path = |p: &str| -> bool {
        if !std::fs::metadata(p).map(|m| m.file_type().is_fifo()).unwrap_or(false) {
            return false;
        }
        match std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(p) {
            Ok(mut f) => f.write_all(format!("{line}\n").as_bytes()).is_ok(),
            Err(_) => false,
        }
    };
    if try_path(path) {
        return true;
    }
    llmd_pid().map(|pid| try_path(&format!("/proc/{pid}/root{path}"))).unwrap_or(false)
}

/// pid посредника (скрипт …/llmd.sh — как в примере из README).
fn llmd_pid() -> Option<u32> {
    let rd = std::fs::read_dir("/proc").ok()?;
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        if let Ok(c) = std::fs::read(format!("/proc/{pid}/cmdline")) {
            if c.split(|&b| b == 0).any(|a| a.ends_with(b"llmd.sh")) {
                return Some(pid);
            }
        }
    }
    None
}

/// Цикл памяти: свой поток, свой замок — сбор и отчёты ядра он не задерживает.
pub fn run(dir: PathBuf, d: Arc<Mutex<crate::sampler::Daemon>>, stop: fn() -> bool, log: fn(&Path, &str)) {
    let st = state();
    {
        let mut m = st.lock().unwrap();
        m.cfg = MemCfg::load(&dir);
        m.dir = dir.clone();
        m.paused = std::fs::read_to_string(dir.join("mem_paused.json")).ok().and_then(|t| serde_json::from_str(&t).ok());
    }
    let mut prot_at = 0i64;
    let mut seek_at = 0i64;
    loop {
        if stop() {
            break;
        }
        let t = util::real_ms();
        // системные защищённые пакеты (роли, клавиатура, SystemUI…) — из ядра, раз в 10 мин
        if t - prot_at > 600_000 {
            if let Ok(g) = d.try_lock() {
                let sh = Shield::from_daemon(&g);
                drop(g);
                st.lock().unwrap().shield = sh;
                prot_at = t;
            }
        }
        let (cfg, poke, has_session, paused) = {
            let mut m = st.lock().unwrap();
            let p = m.poke;
            m.poke = false;
            (m.cfg.clone(), p, m.session.is_some(), m.paused.is_some())
        };
        if !cfg.on {
            if has_session {
                end_session(&st, &dir, "off", log);
            }
            sleep_poll(&st, 5_000, stop);
            continue;
        }
        if !has_session && (poke || t - seek_at >= 10_000) {
            seek_at = t;
            if let Some(pid) = find_llm(&cfg.llm_procs) {
                start_session(&st, &dir, pid, &cfg, log);
            }
        }
        if st.lock().unwrap().session.is_some() {
            session_tick(&st, &dir, &d, &cfg, log);
        }
        if paused {
            paused_tick(&st, &dir, &cfg, log);
        }
        let busy = { let m = st.lock().unwrap(); m.session.is_some() || m.paused.is_some() };
        sleep_poll(&st, if busy { 1_000 } else { 2_000 }, stop);
    }
    // ядро останавливается — вернуть водяной знак Android
    if st.lock().unwrap().session.is_some() {
        end_session(&st, &dir, "zhord_stop", log);
    }
}

fn sleep_poll(st: &Arc<Mutex<MemState>>, ms: u64, stop: fn() -> bool) {
    let mut left = ms;
    while left > 0 && !stop() {
        let s = left.min(250);
        std::thread::sleep(std::time::Duration::from_millis(s));
        left -= s;
        if st.lock().map(|m| m.poke).unwrap_or(false) {
            break;
        }
    }
}

fn start_session(st: &Arc<Mutex<MemState>>, dir: &Path, pid: u32, cfg: &MemCfg, log: fn(&Path, &str)) {
    let info = llm_info(pid);
    let n = now();
    let mut s = Session { t0: util::real_ms(), llm: info.clone(), wsf_from: n.wsf, wsf: cfg.wsf, min_avail_mb: n.avail_mb, max_psi: n.psi_some, min_free_mb: n.free_mb, ..Default::default() };
    if cfg.wsf > 0 && n.wsf != cfg.wsf && write_wsf(cfg.wsf) {
        s.wsf_fixes = 0;
    }
    let mut m = st.lock().unwrap();
    // подготовка (zhord mem free) за последние 2 мин относится к этому сеансу
    if let Some(f) = m.last_free.as_ref().filter(|f| util::real_ms() - f["t"].as_i64().unwrap_or(0) < 120_000) {
        s.prep = Some(json!({"before": f["before"]["avail_mb"], "after": f["after"]["avail_mb"], "target_mb": f["target_mb"], "zram_mb": f["zram_mb"], "ms": f["ms"]}));
        for p in f["pageout"].as_array().into_iter().flatten() {
            if let Ok(x) = serde_json::from_value::<Freed>(p.clone()) {
                s.add_pageout(x.uid, &x.name, (x.mb * MB) as u64);
            }
        }
        s.killed = serde_json::from_value(f["killed"].clone()).unwrap_or_default();
    }
    m.session = Some(s);
    m.now = n.clone();
    drop(m);
    if cfg.keep_free_mb > 0 {
        let st = st.clone();
        std::thread::spawn(move || keeper(st, pid));
    }
    log(dir, &format!("память: модель {} (pid {pid}) загружена, держит {:.0} МБ; свободно {} МБ, водяной знак {} → {}", info.name, info.dmabuf_mb, n.avail_mb, n.wsf, cfg.wsf));
}

/// Хранитель свободной памяти: пока идёт этот сеанс, раз в 100 мс держит MemFree ≥ keep_free_mb.
fn keeper(st: Arc<Mutex<MemState>>, pid: u32) {
    const EV: &str = "/sys/kernel/mi_reclaim/event";
    let has_mi = std::path::Path::new(EV).exists();
    let mut idle_until = 0u64;
    // ядро Жора живёт в фоновом cpuset с nice 10; хранителю нужно успевать — обычный приоритет, все ядра
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        let tid = libc::gettid();
        libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, 0);
        let _ = std::fs::write("/dev/cpuset/foreground/tasks", tid.to_string());
    }
    loop {
        let (lo, hi) = {
            let m = st.lock().unwrap();
            match m.session.as_ref() {
                Some(s) if s.llm.pid == pid => (m.cfg.keep_free_mb, m.cfg.keep_to_mb),
                _ => return,
            }
        };
        if lo == 0 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        let free = memfree_mb();
        let t = util::mono_ms();
        let mut got = None;
        if free < lo && t >= idle_until {
            let want = hi.saturating_sub(free).max(32);
            let t0 = std::time::Instant::now();
            if has_mi {
                // младшие 4 бита — флаги (1 файлы, 2 анонимная); 0 — всё вместе
                let _ = std::fs::write(EV, ((want + 15) & !15).to_string());
            }
            let after = memfree_mb();
            if after <= free {
                // освобождать нечего (или ядро без mi_reclaim) — не крутиться вхолостую
                idle_until = t + 1_000;
            }
            got = Some((want, t0.elapsed().as_millis() as u64));
        }
        let mut m = st.lock().unwrap();
        let Some(s) = m.session.as_mut() else { return };
        s.min_free_mb = s.min_free_mb.min(free);
        if let Some((mb, ms)) = got {
            s.keeps += 1;
            s.keep_mb += mb;
            s.keep_ms += ms;
        }
    }
}

fn memfree_mb() -> u64 {
    util::read_str("/proc/meminfo")
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("MemFree:").and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())))
        .unwrap_or(0)
        / 1024
}

fn end_session(st: &Arc<Mutex<MemState>>, dir: &Path, why: &str, log: fn(&Path, &str)) {
    let Some(mut s) = st.lock().unwrap().session.take() else { return };
    s.t1 = util::real_ms();
    s.end = why.to_string();
    if s.wsf > 0 {
        // вернуть то, что держит Android, а не то, что было в момент старта (его могли сбить сцены)
        let back = android_wsf();
        write_wsf(back);
    }
    // вылеты за сеанс; «защищённые» — список пользователя (системные пакеты в кэше гибнут и без модели)
    let (prot, ours) = {
        let m = st.lock().unwrap();
        (m.cfg.protect.iter().cloned().collect::<BTreeSet<String>>(), m.ours.keys().copied().collect::<BTreeSet<u32>>())
    };
    if let Some(t) = util::run_cmd("dumpsys", &["activity", "exit-info"], 20_000) {
        let ex = parse_exits(&t, s.t0, &prot, &ours);
        let ex: Vec<&Exit> = ex.iter().filter(|e| e.t <= s.t1 + 5_000).collect();
        s.exits = ex.len() as u32;
        s.exits_protected = ex.iter().filter(|e| e.protected).count() as u32;
    }
    save_session(dir, &s);
    log(
        dir,
        &format!(
            "память: сеанс модели закончился ({why}) через {}; дожимов {}, в zram {:.0} МБ, вылетов {} (защищённых {}), меньше всего свободно {} МБ",
            util::fmt_dur((s.t1 - s.t0).max(0) as u64),
            s.passes,
            s.pageout.iter().map(|f| f.mb).sum::<f64>(),
            s.exits,
            s.exits_protected,
            s.min_avail_mb
        ),
    );
    st.lock().unwrap().exits_cache = None;
}

fn session_tick(st: &Arc<Mutex<MemState>>, dir: &Path, d: &Arc<Mutex<crate::sampler::Daemon>>, cfg: &MemCfg, log: fn(&Path, &str)) {
    let pid = st.lock().unwrap().session.as_ref().map(|s| s.llm.pid).unwrap_or(0);
    if !alive(pid, &cfg.llm_procs) {
        let why = if st.lock().unwrap().paused.is_some() { "paused" } else { "model_exit" };
        end_session(st, dir, why, log);
        return;
    }
    let n = now();
    let t = n.t;
    // водяной знак: system_server переписывает его на каждом старте активности
    let fixed = cfg.wsf > 0 && n.wsf != cfg.wsf && write_wsf(cfg.wsf);
    let (need_pass, crit) = {
        let mut m = st.lock().unwrap();
        m.now = n.clone();
        let s = m.session.as_mut().unwrap();
        if fixed {
            s.wsf_fixes += 1;
        }
        s.min_avail_mb = s.min_avail_mb.min(n.avail_mb);
        s.max_psi = s.max_psi.max(n.psi_some);
        if t - s.t0 < 15_000 || s.llm.dmabuf_mb < 1.0 {
            // модель ещё раскладывается по NPU — дочитать, сколько она держит
            s.llm = llm_info(pid);
        }
        let pressure = n.avail_mb < cfg.low_mb || n.psi_some > 15.0;
        let need = pressure && t - m.last_pass >= 10_000;
        if n.avail_mb < cfg.crit_mb {
            if m.crit_since == 0 {
                m.crit_since = t;
            }
        } else {
            m.crit_since = 0;
        }
        let crit = m.crit_since > 0 && t - m.crit_since >= 5_000;
        (need, crit)
    };
    if !need_pass && !crit {
        return;
    }
    let procs = scan();
    let (prot, mut last_po) = {
        let m = st.lock().unwrap();
        (protected_set(cfg, &m.shield, &procs), m.last_po.clone())
    };
    let keep_uids = st.lock().unwrap().shield.uids.clone();
    if need_pass {
        // дожим: фоновые, кого давно не выталкивали или кто заметно подрос; самые крупные, не больше 8 за проход
        let mut c: Vec<&Proc> = procs
            .iter()
            .filter(|p| p.adj >= 300 && !is_protected(p, &prot, &keep_uids) && p.anon_kb >= 8_192)
            .filter(|p| last_po.get(&p.pid).map(|&(at, anon)| t - at >= 120_000 || p.anon_kb > anon + 20_480).unwrap_or(true))
            .collect();
        c.sort_by_key(|p| (std::cmp::Reverse(p.adj >= 900), std::cmp::Reverse(p.anon_kb)));
        let mut got = Vec::new();
        for p in c.into_iter().take(8) {
            if let Some(kb) = pageout(p.pid) {
                last_po.insert(p.pid, (t, p.anon_kb.saturating_sub(kb)));
                if kb > 0 {
                    got.push((p.uid, p.name.clone(), kb));
                }
            }
        }
        let live: BTreeSet<u32> = procs.iter().map(|p| p.pid).collect();
        last_po.retain(|pid, _| live.contains(pid));
        let mut m = st.lock().unwrap();
        m.last_pass = t;
        m.last_po = last_po;
        let s = m.session.as_mut().unwrap();
        s.passes += 1;
        for (uid, name, kb) in &got {
            s.add_pageout(*uid, name, *kb);
        }
    }
    if crit && cfg.pause {
        maybe_pause(st, dir, d, cfg, &procs, &prot, &n, log);
    }
}

/// Тяжёлое приложение на экране и памяти критически мало — попросить посредника выгрузить модель.
fn maybe_pause(st: &Arc<Mutex<MemState>>, dir: &Path, d: &Arc<Mutex<crate::sampler::Daemon>>, cfg: &MemCfg, procs: &[Proc], _prot: &BTreeSet<String>, n: &Now, log: fn(&Path, &str)) {
    if st.lock().unwrap().paused.is_some() || cfg.llm_ctl.is_empty() {
        return;
    }
    let Some((pkg, user)) = top_activity() else { return };
    // своё приложение пользователя из списка защищённых (терминал с клиентом модели и т. п.) — модель ему и нужна
    if cfg.protect.iter().any(|p| p == &pkg) || pkg == crate::watch::APP_PKG {
        return;
    }
    let mine: Vec<&Proc> = procs.iter().filter(|p| p.pkg == pkg && p.uid / 100_000 == user).collect();
    let Some(top) = mine.iter().max_by_key(|p| p.rss_kb + p.swap_kb).copied() else { return };
    // память приложения: все его процессы
    let app_kb: u64 = mine.iter().map(|p| p.rss_kb + p.swap_kb).sum();
    let app_mb = app_kb as f64 / MB;
    if app_mb < cfg.heavy_mb as f64 {
        return;
    }
    let sent = llmd_send(&cfg.llm_ctl, "pause zhor");
    let p = Paused { t: util::real_ms(), pkg: top.pkg.clone(), uid: top.uid, app_mb, avail_mb: n.avail_mb, sent };
    log(dir, &format!("память: на экране {} ({app_mb:.0} МБ), свободно {} МБ — прошу выгрузить модель{}", top.pkg, n.avail_mb, if sent { "" } else { " — посредник не ответил" }));
    st.lock().unwrap().paused = Some(p.clone());
    // пауза переживает перезапуск ядра: иначе модель так и останется выгруженной
    if let Ok(j) = serde_json::to_string(&p) {
        let _ = std::fs::write(dir.join("mem_paused.json"), j);
    }
    if sent {
        let a = crate::watch::Alert {
            id: format!("llm_pause@{}", p.t),
            t: p.t,
            rule: "llm".into(),
            key: "llm".into(),
            level: "info".into(),
            title: "Жор выгрузил модель".into(),
            text: format!(
                "На экране {} — оно занимает {:.1} ГБ, и памяти осталось {} МБ. Чтобы Android не выбивал приложения, Жор попросил выгрузить локальную модель; она вернётся сама, когда вы уйдёте из {}.",
                top.pkg,
                app_mb / 1024.0,
                n.avail_mb,
                top.pkg
            ),
            uid: Some(top.uid),
            pkg: Some(top.pkg.clone()),
            from: p.t - 60_000,
            to: p.t,
            sent: false,
        };
        let d = d.clone();
        std::thread::spawn(move || {
            let (ok, _) = crate::watch::deliver(&a);
            let mut a = a;
            a.sent = ok;
            if let Ok(mut g) = d.lock() {
                g.watch.record(a);
            }
        });
    }
}

/// Модель на паузе: вернуть, когда тяжёлое приложение ушло с экрана (30 с подряд).
fn paused_tick(st: &Arc<Mutex<MemState>>, dir: &Path, cfg: &MemCfg, log: fn(&Path, &str)) {
    let Some(p) = st.lock().unwrap().paused.clone() else { return };
    let t = util::real_ms();
    if t - p.t < 15_000 {
        return;
    }
    {
        let mut m = st.lock().unwrap();
        if t - m.top_at < 3_000 {
            return;
        }
        m.top_at = t;
    }
    let top = top_activity();
    let still = top.as_ref().map(|(pkg, user)| *pkg == p.pkg && *user == p.uid / 100_000).unwrap_or(false);
    // вернулись в своё защищённое (терминал с клиентом модели) — модель нужна сразу; ушли в другое — подождать 30 с
    let back_home = top.as_ref().map(|(pkg, _)| cfg.protect.iter().any(|x| x == pkg)).unwrap_or(false);
    let mut m = st.lock().unwrap();
    if still {
        m.gone_since = 0;
        return;
    }
    if m.gone_since == 0 {
        m.gone_since = t;
    }
    if t - m.gone_since < if back_home { 2_000 } else { 30_000 } {
        return;
    }
    m.gone_since = 0;
    m.paused = None;
    m.poke = true;
    drop(m);
    let _ = std::fs::remove_file(dir.join("mem_paused.json"));
    let ok = llmd_send(&cfg.llm_ctl, "resume zhor");
    log(dir, &format!("память: {} ушло с экрана — прошу вернуть модель{}", p.pkg, if ok { "" } else { " — посредник не ответил" }));
}

// ───────────────────────────── запросы ─────────────────────────────

/// Подготовка к загрузке: освободить до `until_mb` (или ещё `mb`) и запомнить итог для сеанса.
pub fn handle_free(raw: &Value) -> Value {
    let st = state();
    let (cfg, sys) = {
        let m = st.lock().unwrap();
        (m.cfg.clone(), m.shield.clone())
    };
    let n = now();
    let target = if let Some(u) = raw["until_mb"].as_u64() {
        u
    } else if let Some(mb) = raw["mb"].as_u64() {
        n.avail_mb + mb
    } else {
        cfg.need_mb
    };
    let kill = raw["kill"].as_bool().unwrap_or(true);
    let r = free(&cfg, &sys, target, kill);
    let mut m = st.lock().unwrap();
    for k in r["killed"].as_array().into_iter().flatten() {
        if let Some(pid) = k["pid"].as_u64() {
            m.ours.insert(pid as u32, k["t"].as_i64().unwrap_or(0));
        }
    }
    let cut = util::real_ms() - 3 * 86_400_000;
    m.ours.retain(|_, t| *t >= cut);
    m.last_free = Some(r.clone());
    m.poke = true;
    r
}

/// Состояние для приложения и CLI. `exits: true` — ещё вылеты (с `since`, по умолчанию 24 ч).
pub fn handle(raw: &Value, dir: &Path, log: fn(&Path, &str)) -> Value {
    let st = state();
    if let Some(set) = raw.get("set").filter(|v| v.is_object()) {
        let mut m = st.lock().unwrap();
        let c = m.cfg.merged(set);
        c.save(dir);
        m.cfg = c;
        m.poke = true;
        drop(m);
        log(dir, "память: настройки изменены");
    }
    if raw["poke"].as_bool().unwrap_or(false) {
        st.lock().unwrap().poke = true;
    }
    let n = now();
    let (cfg, session, paused, last_free, mut prot, ours) = {
        let m = st.lock().unwrap();
        (m.cfg.clone(), m.session.clone(), m.paused.clone(), m.last_free.clone(), m.shield.pkgs.clone(), m.ours.keys().copied().collect::<BTreeSet<u32>>())
    };
    prot.extend(cfg.protect.iter().cloned());
    let llm = session.as_ref().map(|s| llm_info(s.llm.pid)).or_else(|| find_llm(&cfg.llm_procs).map(llm_info));
    let mut o = json!({
        "cfg": cfg, "now": n, "llm": llm, "session": session, "paused": paused, "last_free": last_free,
        "sessions": sessions(dir, raw["n"].as_u64().unwrap_or(10) as usize),
        "protect": prot,
    });
    if raw["exits"].as_bool().unwrap_or(false) {
        let since = raw["since"].as_i64().unwrap_or(util::real_ms() - 86_400_000);
        let t = util::real_ms();
        let cached = st.lock().unwrap().exits_cache.clone().filter(|(at, s, _)| t - at < 30_000 && *s == since);
        let ex = match cached {
            Some((_, _, v)) => v,
            None => {
                let user: BTreeSet<String> = cfg.protect.iter().cloned().collect();
                let v = util::run_cmd("dumpsys", &["activity", "exit-info"], 20_000).map(|t| parse_exits(&t, since, &user, &ours)).unwrap_or_default();
                st.lock().unwrap().exits_cache = Some((t, since, v.clone()));
                v
            }
        };
        o["exits"] = json!(ex.iter().take(raw["limit"].as_u64().unwrap_or(300) as usize).collect::<Vec<_>>());
        o["exits_total"] = json!(ex.len());
        o["exits_since"] = json!(since);
    }
    o
}

/// Ядро останавливается или «вернуть всё»: отдать водяной знак Android.
pub fn release() {
    if let Some(st) = MEM.get() {
        if let Ok(m) = st.lock() {
            if m.session.as_ref().map(|s| s.wsf > 0).unwrap_or(false) {
                write_wsf(android_wsf());
            }
        }
    }
}

// ───────────────────────────── текст для CLI ─────────────────────────────

pub fn render(v: &Value) -> String {
    let mut s = String::new();
    let n = &v["now"];
    s += &format!(
        "Память: свободно {} МБ (MemFree {}), своп {} / {} МБ, zram {} МБ под {} МБ, PSI {:.1} % (полный {:.1}), водяной знак {}\n",
        n["avail_mb"], n["free_mb"], n["swap_used_mb"], n["swap_total_mb"], n["zram_mb"], n["zram_orig_mb"], n["psi_some"].as_f64().unwrap_or(0.0), n["psi_full"].as_f64().unwrap_or(0.0), n["wsf"]
    );
    match v["llm"].as_object() {
        Some(l) => s += &format!("Модель: {} (pid {}) держит {:.0} МБ закреплённой памяти, RSS {:.0} МБ, своп {:.0} МБ\n", l["name"].as_str().unwrap_or("?"), l["pid"], l["dmabuf_mb"].as_f64().unwrap_or(0.0), l["rss_mb"].as_f64().unwrap_or(0.0), l["swap_mb"].as_f64().unwrap_or(0.0)),
        None => s += "Модель не загружена\n",
    }
    if let Some(p) = v["paused"].as_object() {
        s += &format!("Модель на паузе: на экране {} ({:.0} МБ)\n", p["pkg"].as_str().unwrap_or("?"), p["app_mb"].as_f64().unwrap_or(0.0));
    }
    if let Some(ss) = v["session"].as_object() {
        let po: f64 = ss["pageout"].as_array().map(|a| a.iter().filter_map(|x| x["mb"].as_f64()).sum()).unwrap_or(0.0);
        s += &format!(
            "Сеанс с {}: дожимов {}, в zram {:.0} МБ, хранитель догонял MemFree {} раз ({} МБ, {} мс, меньше всего {} МБ), меньше всего доступно {} МБ, PSI до {:.0} %\n",
            crate::report::fmt_time(ss["t0"].as_i64().unwrap_or(0)),
            ss["passes"],
            po,
            ss["keeps"],
            ss["keep_mb"],
            ss["keep_ms"],
            ss["min_free_mb"],
            ss["min_avail_mb"],
            ss["max_psi"].as_f64().unwrap_or(0.0)
        );
    }
    if let Some(f) = v["last_free"].as_object() {
        s += &format!(
            "Последняя подготовка {}: {} → {} МБ (цель {}), в zram {:.0} МБ, убито {}, {} мс\n",
            crate::report::fmt_time(f["t"].as_i64().unwrap_or(0)),
            f["before"]["avail_mb"],
            f["after"]["avail_mb"],
            f["target_mb"],
            f["zram_mb"].as_f64().unwrap_or(0.0),
            f["killed"].as_array().map(|a| a.len()).unwrap_or(0),
            f["ms"]
        );
    }
    if let Some(ex) = v["exits"].as_array() {
        let prot = ex.iter().filter(|e| e["protected"].as_bool().unwrap_or(false)).count();
        s += &format!("\nВылеты от нехватки памяти: {} (защищённых {})\n", ex.len(), prot);
        for e in ex.iter().take(40) {
            s += &format!(
                "  {} {:<5} {:>3} {:<44} {}{}\n",
                crate::report::fmt_time(e["t"].as_i64().unwrap_or(0)),
                e["by"].as_str().unwrap_or(""),
                e["imp"],
                format!("{}{}", e["proc"].as_str().unwrap_or(""), if e["user"].as_u64().unwrap_or(0) > 0 { format!(" (u{})", e["user"]) } else { String::new() }),
                e["desc"].as_str().filter(|d| !d.is_empty() && *d != "null").unwrap_or(e["reason"].as_str().unwrap_or("")),
                if e["protected"].as_bool().unwrap_or(false) { "  ← защищённое" } else { "" }
            );
        }
    }
    s
}

pub fn render_free(v: &Value) -> String {
    let mut s = format!(
        "Свободно было {} МБ, стало {} МБ (цель {} — {}), в zram {:.0} МБ, {} мс\n",
        v["before"]["avail_mb"],
        v["after"]["avail_mb"],
        v["target_mb"],
        if v["reached"].as_bool().unwrap_or(false) { "есть" } else { "не дотянул" },
        v["zram_mb"].as_f64().unwrap_or(0.0),
        v["ms"]
    );
    let mut po: Vec<&Value> = v["pageout"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    po.sort_by(|a, b| b["mb"].as_f64().partial_cmp(&a["mb"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    if !po.is_empty() {
        s += &format!("В zram ({}):", po.len());
        for p in po.iter().take(12) {
            s += &format!(" {} {:.0};", p["name"].as_str().unwrap_or(""), p["mb"].as_f64().unwrap_or(0.0));
        }
        s += "\n";
    }
    if let Some(k) = v["killed"].as_array().filter(|a| !a.is_empty()) {
        s += &format!("Убито ({}):", k.len());
        for p in k {
            s += &format!(" {} (adj {}, {:.0} МБ);", p["name"].as_str().unwrap_or(""), p["adj"], p["mb"].as_f64().unwrap_or(0.0));
        }
        s += "\n";
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anon_ranges_only_private_anon() {
        let maps = "\
12c00000-2ac00000 rw-p 00000000 00:00 0                                  [anon:dalvik-main space]
70000000-70001000 r--p 00000000 fd:00 1234                               /system/framework/boot.art
7f000000-7f100000 rw-p 00000000 00:00 0
7f100000-7f200000 rw-s 00000000 00:01 77                                 /dev/ashmem/x (deleted)
7f200000-7f201000 ---p 00000000 00:00 0
7ffd0000-7fff0000 rw-p 00000000 00:00 0                                  [stack]
7fff0000-7fff1000 r--p 00000000 00:00 0                                  [vvar]
5555000-5556000 rw-p 00000000 00:00 0                                    [heap]
";
        let r = anon_ranges(maps);
        assert_eq!(r.len(), 4);
        assert_eq!(r[0], (0x12c00000, 0x18000000));
        assert_eq!(r[1].0, 0x7f000000);
    }

    #[test]
    fn psi_and_meminfo() {
        let (s, f) = parse_psi("some avg10=4.37 avg60=3.75 avg300=1.06 total=1\nfull avg10=0.46 avg60=0 avg300=0 total=2\n");
        assert!((s - 4.37).abs() < 1e-9 && (f - 0.46).abs() < 1e-9);
        let m = parse_meminfo("MemTotal:       15475500 kB\nMemFree:          177624 kB\nMemAvailable:    7869808 kB\n");
        assert_eq!(m["MemAvailable"], 7_869_808);
    }

    #[test]
    fn exits_umms_lmkd_and_protected() {
        let t = "\
ACTIVITY MANAGER PROCESS EXIT INFO (dumpsys activity exit-info)
  package: com.example.messenger
    Historical Process Exit for uid=1010200
        ApplicationExitInfo #0:
          timestamp=2026-12-01 16:27:05.138 pid=31000 realUid=1010200 packageUid=1010200 definingUid=1010200 user=10
          process=com.example.messenger reason=13 (OTHER KILLS BY SYSTEM) subreason=0 (UNKNOWN) status=0
          importance=300 pss=60MB rss=180MB state=empty trace=null
          description=umms_selfcheck
          anrInfo=null
        ApplicationExitInfo #1:
          timestamp=2026-12-01 16:26:17.619 pid=30990 realUid=1010200 packageUid=1010200 definingUid=1010200 user=10
          process=com.example.messenger reason=3 (LOW_MEMORY) subreason=0 (UNKNOWN) status=0
          importance=300 pss=0,00 rss=0,00 state=empty trace=null
          description=null
          anrInfo=null
  package: com.example.app
    Historical Process Exit for uid=10200
        ApplicationExitInfo #0:
          timestamp=2026-12-01 16:20:00.000 pid=555 realUid=10200 packageUid=10200 definingUid=10200 user=0
          process=com.example.app:bg reason=10 (USER REQUESTED) subreason=0 (UNKNOWN) status=0
          importance=400 pss=1MB rss=1,5GB state=empty trace=null
          description=stop com.example.app
          anrInfo=null
        ApplicationExitInfo #1:
          timestamp=2026-12-01 16:19:00.000 pid=777 realUid=10200 packageUid=10200 definingUid=10200 user=0
          process=com.example.app reason=6 (SIGNALED) subreason=0 (UNKNOWN) status=9
          importance=400 pss=1MB rss=1,5GB state=empty trace=null
          description=null
          anrInfo=null
";
        let prot: BTreeSet<String> = ["com.example.messenger".to_string()].into();
        let ours: BTreeSet<u32> = [777].into();
        let v = parse_exits(t, 0, &prot, &ours);
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].by, "umms");
        assert!(v[0].protected);
        assert_eq!(v[0].user, 10);
        assert_eq!(v[0].uid, 1_010_200);
        assert_eq!(v[0].imp, 300);
        assert!((v[0].rss_mb - 180.0).abs() < 1e-9);
        assert_eq!(v[1].by, "lmkd");
        assert_eq!(v[2].by, "zhor");
        assert!((v[2].rss_mb - 1536.0).abs() < 1e-6);
        assert!(!v[2].protected);
        // since отсекает старое
        let since = v[1].t;
        assert_eq!(parse_exits(t, since, &prot, &ours).len(), 2);
    }

    #[test]
    fn top_activity_line() {
        let t = "ACTIVITY MANAGER ACTIVITIES\n  Display #0\n    topResumedActivity=ActivityRecord{204099257 u10 com.example.app/.MainActivity t6887}\n";
        assert_eq!(parse_top_activity(t), Some(("com.example.app".to_string(), 10)));
        assert_eq!(parse_top_activity("nothing"), None);
    }

    #[test]
    fn civil_days() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2026, 12, 1), 20_788);
    }

    #[test]
    fn cfg_clamps_and_merges() {
        let c = MemCfg::default().merged(&json!({"wsf": 5000, "protect": ["com.example.term", "bad pkg", "com.example.term"], "nope": 1}));
        assert_eq!(c.wsf, 1000);
        assert_eq!(c.protect, vec!["com.example.term".to_string()]);
        let c = MemCfg::default().merged(&json!({"wsf": 0}));
        assert_eq!(c.wsf, 0);
    }
}

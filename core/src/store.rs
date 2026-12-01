//! Корзины по времени (≈1 мин, однородные по экрану/зарядке), запись на диск, выборка.

use crate::names::Name;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ThrRec {
    pub n: Name,
    /// CPU-время, мс
    pub t: u64,
    /// энергия, мА·с
    pub e: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProcRec {
    pub uid: u32,
    pub n: Name,
    #[serde(default, skip_serializing_if = "is_false")]
    pub k: bool,
    pub t: u64,
    pub e: f64,
    #[serde(default, skip_serializing_if = "is_zero32")]
    pub st: u32,
    /// изолированный процесс (рендер WebView и т.п.): uid приложения-хозяина
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h: Option<u32>,
    pub th: Vec<ThrRec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WsRec {
    pub n: String,
    pub ac: u64,
    pub wk: u64,
    pub ms: u64,
    pub pv: u64,
}

/// (0.8) Сеть приложения за отрезок между замерами `dumpsys netstats`: принято/отправлено пакетов
/// и байт. Замер — раз в 5 мин и на смене экрана/зарядки, разность лежит в корзине, где замер снят
/// (а относится к её состоянию: экран, зарядка).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetRec {
    pub u: u32,
    pub rp: u64,
    pub rb: u64,
    #[serde(default)]
    pub tp: u64,
    #[serde(default)]
    pub tb: u64,
}

fn is_false(b: &bool) -> bool {
    !*b
}
fn is_zero32(v: &u32) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Bucket {
    /// начало/конец, настенное время мс
    pub t0: i64,
    pub t1: i64,
    /// всего / бодрствовал / спал, мс
    pub span: u64,
    pub awake: u64,
    pub susp: u64,
    pub scr: bool,
    pub plug: bool,
    /// средняя яркость при включённом экране 0..1
    pub bright: f64,
    /// по кулоновскому счётчику: израсходовано мкА·ч (>0 — разряд)
    pub cc_uah: i64,
    pub cc_ok: bool,
    /// интеграл тока по замерам, мА·с
    pub cur_mas: f64,
    pub lvl0: u8,
    pub lvl1: u8,
    pub mv: f64,
    pub temp: f64,
    /// модель: потоки CPU / CPU в простое (бодрствование) / экран, мА·с
    pub cpu_mas: f64,
    pub base_mas: f64,
    pub scr_mas: f64,
    pub procs: Vec<ProcRec>,
    pub ws: Vec<WsRec>,
    pub sok: u64,
    pub sfail: u64,
    pub rr: Vec<(String, u64)>,
    /// [кластер][частота] тики CPU (все потоки)
    pub freq: Vec<Vec<u64>>,
    /// GPU занят, доля 0..1 (по kgsl), среднее
    pub gpu: f64,
    pub ticks: u32,
    /// (0.8) сеть по приложениям (см. NetRec); пусто — замера в этой корзине не было
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub net: Vec<NetRec>,
}

pub const MAX_THREADS_PER_PROC: usize = 20;

impl Bucket {
    /// Сжатие перед записью: потоки — топ-N + «прочие».
    pub fn compact(&mut self) {
        for p in &mut self.procs {
            if p.th.len() > MAX_THREADS_PER_PROC {
                p.th.sort_by(|a, b| b.e.partial_cmp(&a.e).unwrap_or(std::cmp::Ordering::Equal));
                let rest: Vec<ThrRec> = p.th.split_off(MAX_THREADS_PER_PROC - 1);
                let mut o = ThrRec { n: "<прочие потоки>".into(), t: 0, e: 0.0 };
                for r in rest {
                    o.t += r.t;
                    o.e += r.e;
                }
                p.th.push(o);
            }
            for t in &mut p.th {
                t.e = (t.e * 1000.0).round() / 1000.0;
            }
            p.e = (p.e * 1000.0).round() / 1000.0;
        }
        self.procs.sort_by(|a, b| b.e.partial_cmp(&a.e).unwrap_or(std::cmp::Ordering::Equal));
    }
}

/// Аккумулятор открытой корзины: процессы по ключу (uid, имя).
#[derive(Default)]
pub struct OpenBucket {
    pub b: Bucket,
    pub procs: HashMap<(u32, String, Option<u32>), (ProcRec, HashMap<String, ThrRec>)>,
    pub ws: HashMap<String, WsRec>,
    pub rr: HashMap<String, u64>,
    pub bright_ms: f64,
    pub on_ms: u64,
    pub gpu_sum: f64,
    pub gpu_n: u32,
    pub mv_sum: f64,
}

impl OpenBucket {
    pub fn finish(mut self) -> Bucket {
        let mut b = std::mem::take(&mut self.b);
        b.procs = self
            .procs
            .into_values()
            .map(|(mut p, th)| {
                p.th = th.into_values().collect();
                p
            })
            .collect();
        b.ws = self.ws.into_values().collect();
        b.ws.sort_by(|a, b| b.ms.cmp(&a.ms));
        b.rr = self.rr.into_iter().collect();
        b.bright = if self.on_ms > 0 { self.bright_ms / self.on_ms as f64 } else { 0.0 };
        b.gpu = if self.gpu_n > 0 { self.gpu_sum / self.gpu_n as f64 } else { 0.0 };
        b.mv = if b.ticks > 0 { self.mv_sum / b.ticks as f64 } else { 0.0 };
        b.compact();
        b
    }
}

/// Окно «сжатых» корзин: длинные отчёты (больше [`COARSE_FROM_MS`]) по закрытым дням читают
/// склейку соседних минутных корзин одного состояния в куски до 15 мин — в разы меньше разбора.
pub const COARSE_MS: i64 = 15 * 60_000;
pub const COARSE_FROM_MS: i64 = 30 * 3_600_000;

/// Склейка корзин одного состояния (экран, зарядка, счётчик) подряд, без разрывов, в пределах
/// окна [`COARSE_MS`] по настенным часам. Суммы те же, что у исходных корзин.
pub fn coarsen(src: Vec<Bucket>) -> Vec<Bucket> {
    #[derive(Default)]
    struct Acc {
        b: Bucket,
        procs: HashMap<(u32, String, Option<u32>), (ProcRec, HashMap<String, ThrRec>)>,
        ws: HashMap<String, WsRec>,
        rr: HashMap<String, u64>,
        net: HashMap<u32, NetRec>,
        bright_w: f64,
        on_ms: f64,
        gpu_w: f64,
        mv_w: f64,
        temp_w: f64,
    }
    fn add(a: &mut Acc, x: Bucket) {
        let first = a.b.ticks == 0 && a.b.span == 0;
        let b = &mut a.b;
        if first {
            b.t0 = x.t0;
            b.lvl0 = x.lvl0;
            b.scr = x.scr;
            b.plug = x.plug;
            b.cc_ok = x.cc_ok;
        }
        b.t1 = x.t1;
        b.lvl1 = x.lvl1;
        b.span += x.span;
        b.awake += x.awake;
        b.susp += x.susp;
        b.cc_uah += x.cc_uah;
        b.cur_mas += x.cur_mas;
        b.cpu_mas += x.cpu_mas;
        b.base_mas += x.base_mas;
        b.scr_mas += x.scr_mas;
        b.sok += x.sok;
        b.sfail += x.sfail;
        b.ticks += x.ticks;
        if x.scr {
            a.bright_w += x.bright * x.span as f64;
            a.on_ms += x.span as f64;
        }
        a.gpu_w += x.gpu * x.awake as f64;
        a.mv_w += x.mv * x.ticks as f64;
        a.temp_w += x.temp * x.ticks as f64;
        b.temp = x.temp;
        if b.freq.len() < x.freq.len() {
            b.freq.resize(x.freq.len(), Vec::new());
        }
        for (dst, v) in b.freq.iter_mut().zip(x.freq) {
            if dst.len() < v.len() {
                dst.resize(v.len(), 0);
            }
            for (d, t) in dst.iter_mut().zip(v) {
                *d += t;
            }
        }
        for p in x.procs {
            let e = a.procs.entry((p.uid, p.n.to_string(), p.h)).or_insert_with(|| {
                (ProcRec { uid: p.uid, n: p.n.clone(), k: p.k, h: p.h, ..Default::default() }, HashMap::new())
            });
            e.0.t += p.t;
            e.0.e += p.e;
            e.0.st += p.st;
            for t in p.th {
                let r = e.1.entry(t.n.to_string()).or_insert_with(|| ThrRec { n: t.n, t: 0, e: 0.0 });
                r.t += t.t;
                r.e += t.e;
            }
        }
        for w in x.ws {
            let r = a.ws.entry(w.n.clone()).or_insert_with(|| WsRec { n: w.n.clone(), ..Default::default() });
            r.ac += w.ac;
            r.wk += w.wk;
            r.ms += w.ms;
            r.pv += w.pv;
        }
        for (n, c) in x.rr {
            *a.rr.entry(n).or_default() += c;
        }
        for r in x.net {
            let d = a.net.entry(r.u).or_insert_with(|| NetRec { u: r.u, ..Default::default() });
            d.rp += r.rp;
            d.rb += r.rb;
            d.tp += r.tp;
            d.tb += r.tb;
        }
    }
    fn finish(a: Acc) -> Bucket {
        let mut b = a.b;
        b.procs = a
            .procs
            .into_values()
            .map(|(mut p, th)| {
                p.th = th.into_values().collect();
                p
            })
            .collect();
        b.ws = a.ws.into_values().collect();
        b.ws.sort_by(|x, y| y.ms.cmp(&x.ms));
        b.rr = a.rr.into_iter().collect();
        b.rr.sort();
        b.net = a.net.into_values().collect();
        b.net.sort_by_key(|r| r.u);
        b.bright = if a.on_ms > 0.0 { a.bright_w / a.on_ms } else { 0.0 };
        b.gpu = if b.awake > 0 { a.gpu_w / b.awake as f64 } else { 0.0 };
        if b.ticks > 0 {
            b.mv = a.mv_w / b.ticks as f64;
            b.temp = a.temp_w / b.ticks as f64;
        }
        b.compact();
        b
    }
    let mut out = Vec::new();
    let mut cur: Option<Acc> = None;
    for x in src {
        let same = cur.as_ref().is_some_and(|a| {
            a.b.scr == x.scr
                && a.b.plug == x.plug
                && a.b.cc_ok == x.cc_ok
                && (x.t0 - a.b.t1).abs() <= 5_000
                && a.b.t0.div_euclid(COARSE_MS) == x.t0.div_euclid(COARSE_MS)
        });
        if !same {
            if let Some(a) = cur.take() {
                out.push(finish(a));
            }
            cur = Some(Acc::default());
        }
        add(cur.as_mut().unwrap(), x);
    }
    if let Some(a) = cur.take() {
        out.push(finish(a));
    }
    out
}

fn read_buckets(f: &std::path::Path) -> Vec<Bucket> {
    let Ok(fh) = File::open(f) else { return Vec::new() };
    let mut v: Vec<Bucket> =
        BufReader::new(fh).lines().map_while(Result::ok).filter_map(|l| serde_json::from_str::<Bucket>(&l).ok()).collect();
    v.sort_by_key(|b| b.t0);
    v
}

/// Сжатые корзины закрытого дня: из кэша buckets/coarse/ДАТА.jsonl, если он не старше минутного
/// файла, иначе собрать заново и записать (через .tmp + rename — безопасно при гонке двух сборщиков).
fn coarse_day(fine: &std::path::Path) -> Vec<Bucket> {
    let (Some(dir), Some(name)) = (fine.parent(), fine.file_name()) else { return Vec::new() };
    let cdir = dir.join("coarse");
    let cpath = cdir.join(name);
    let mtime = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    if let (Some(c), Some(f)) = (mtime(&cpath), mtime(fine)) {
        if c >= f {
            return read_buckets(&cpath);
        }
    }
    let v = coarsen(read_buckets(fine));
    let _ = std::fs::create_dir_all(&cdir);
    let tmp = cdir.join(format!("{}.{}.tmp", name.to_string_lossy(), std::process::id() as u64 * 1000 + crate::util::mono_ms() % 1000));
    let mut text = String::new();
    for b in &v {
        if let Ok(s) = serde_json::to_string(b) {
            text.push_str(&s);
            text.push('\n');
        }
    }
    if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, &cpath).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    v
}

/// Начало текущих местных суток, мс.
fn today_start(now: i64) -> i64 {
    let off = local_offset_ms(now);
    (now + off).div_euclid(86_400_000) * 86_400_000 - off
}

pub struct Store {
    pub dir: PathBuf,
    pub mem: VecDeque<Bucket>,
    pub keep_mem_ms: i64,
    pub keep_disk_days: i64,
    last_day: String,
}

pub(crate) fn day_of(t: i64) -> String {
    // локальная дата телефона (смещение часового пояса из libc)
    let off = local_offset_ms(t);
    let days = (t + off).div_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

pub(crate) fn local_offset_ms(t: i64) -> i64 {
    let secs = (t / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    tm.tm_gmtoff as i64 * 1000
}

/// Алгоритм Говарда Хиннанта: дни с эпохи → (год, месяц, день).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

impl Store {
    pub fn open(dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(dir.join("buckets"));
        let mut s = Store { dir, mem: VecDeque::new(), keep_mem_ms: 3 * 86_400_000, keep_disk_days: 10, last_day: String::new() };
        s.load_recent();
        s.prune_disk();
        s.spawn_coarsen();
        s
    }

    /// Заранее, в фоне и с низким приоритетом, сжать закрытые дни, у которых нет свежего кэша, —
    /// чтобы первый длинный отчёт после полуночи или обновления не платил за это сам.
    pub fn spawn_coarsen(&self) {
        let today = day_of(crate::util::real_ms());
        let todo: Vec<PathBuf> = self
            .files()
            .into_iter()
            .filter(|f| f.file_stem().map(|s| *s.to_string_lossy() < *today.as_str()).unwrap_or(false))
            .collect();
        if todo.is_empty() {
            return;
        }
        std::thread::spawn(move || {
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, 0, 19);
            }
            for f in todo {
                coarse_day(&f);
            }
        });
    }

    fn files(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(self.dir.join("buckets"))
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.extension().map(|x| x == "jsonl").unwrap_or(false)).collect())
            .unwrap_or_default();
        v.sort();
        v
    }

    fn load_recent(&mut self) {
        let now = crate::util::real_ms();
        let from = now - self.keep_mem_ms;
        let from_day = day_of(from);
        for f in self.files() {
            let name = f.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            if name < from_day {
                continue;
            }
            if let Ok(fh) = File::open(&f) {
                for line in BufReader::new(fh).lines().map_while(Result::ok) {
                    if let Ok(b) = serde_json::from_str::<Bucket>(&line) {
                        if b.t1 >= from {
                            self.mem.push_back(b);
                        }
                    }
                }
            }
        }
        self.mem.make_contiguous().sort_by_key(|b| b.t0);
    }

    pub fn prune_disk(&self) {
        let cut = day_of(crate::util::real_ms() - self.keep_disk_days * 86_400_000);
        for f in self.files() {
            let name = f.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            if name < cut {
                let _ = std::fs::remove_file(f);
            }
        }
        self.prune_coarse();
    }

    /// Кэш сжатых дней без минутного файла (удалён очисткой) — убрать; брошенные .tmp — тоже.
    fn prune_coarse(&self) {
        let cdir = self.dir.join("buckets").join("coarse");
        let Ok(rd) = std::fs::read_dir(&cdir) else { return };
        for e in rd.filter_map(|e| e.ok()) {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let orphan = !name.ends_with(".jsonl") || !self.dir.join("buckets").join(&name).exists();
            let old_tmp = name.ends_with(".tmp")
                && e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|d| d.as_secs() > 3600).unwrap_or(true);
            if (name.ends_with(".jsonl") && orphan) || old_tmp {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    pub fn push(&mut self, b: Bucket) {
        let day = day_of(b.t0);
        if day != self.last_day {
            self.last_day = day.clone();
            self.prune_disk();
        }
        let path = self.dir.join("buckets").join(format!("{day}.jsonl"));
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
            if let Ok(s) = serde_json::to_string(&b) {
                let _ = writeln!(f, "{s}");
            }
        }
        self.mem.push_back(b);
        let cut = crate::util::real_ms() - self.keep_mem_ms;
        while self.mem.front().map(|b| b.t1 < cut).unwrap_or(false) {
            self.mem.pop_front();
        }
    }

    /// Корзины, пересекающие [from, to]. Старые — с диска.
    pub fn range(&self, from: i64, to: i64) -> Vec<Bucket> {
        let mem_from = self.mem.front().map(|b| b.t0).unwrap_or(i64::MAX);
        let mut out = Vec::new();
        if from < mem_from {
            let fd = day_of(from);
            let md = day_of(mem_from.min(to));
            for f in self.files() {
                let name = f.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                if name < fd || name > md {
                    continue;
                }
                if let Ok(fh) = File::open(&f) {
                    for line in BufReader::new(fh).lines().map_while(Result::ok) {
                        if let Ok(b) = serde_json::from_str::<Bucket>(&line) {
                            if b.t1 > from && b.t0 < to && b.t0 < mem_from {
                                out.push(b);
                            }
                        }
                    }
                }
            }
        }
        out.extend(self.mem.iter().filter(|b| b.t1 > from && b.t0 < to).cloned());
        out.sort_by_key(|b| b.t0);
        out
    }

    /// Как [`range`], но закрытые дни — сжатыми корзинами (см. [`coarsen`]); сегодня — из памяти,
    /// минутными. Для длинных отчётов: те же суммы, лента не мельче 15 мин.
    pub fn range_coarse(&self, from: i64, to: i64) -> Vec<Bucket> {
        let ts = today_start(crate::util::real_ms());
        let (fd, td) = (day_of(from), day_of(to.min(ts - 1)));
        let mut out = Vec::new();
        if from < ts {
            for f in self.files() {
                let name = f.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                if name < fd || name > td {
                    continue;
                }
                out.extend(coarse_day(&f).into_iter().filter(|b| b.t1 > from && b.t0 < to && b.t0 < ts));
            }
        }
        if to > ts {
            out.extend(self.range(from.max(ts), to).into_iter().filter(|b| b.t0 >= ts));
        }
        out.sort_by_key(|b| b.t0);
        out
    }

    /// Удалить записи: все (None) или раньше `before`. → (удалено файлов, освобождено байт)
    pub fn prune(&mut self, before: Option<i64>) -> (u64, u64) {
        let (mut n, mut freed) = (0u64, 0u64);
        for f in self.files() {
            let size = std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
            let day = f.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            match before {
                None => {
                    if std::fs::remove_file(&f).is_ok() {
                        n += 1;
                        freed += size;
                    }
                }
                Some(b) => {
                    let bd = day_of(b);
                    if day < bd {
                        if std::fs::remove_file(&f).is_ok() {
                            n += 1;
                            freed += size;
                        }
                    } else if day == bd {
                        let kept: Vec<String> = File::open(&f)
                            .map(|fh| {
                                BufReader::new(fh)
                                    .lines()
                                    .map_while(Result::ok)
                                    .filter(|l| serde_json::from_str::<Bucket>(l).map(|x| x.t1 >= b).unwrap_or(false))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let mut text = kept.join("\n");
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        let _ = std::fs::write(&f, &text);
                        freed += size.saturating_sub(text.len() as u64);
                    }
                }
            }
        }
        match before {
            None => self.mem.clear(),
            Some(b) => self.mem.retain(|x| x.t1 >= b),
        }
        self.prune_coarse();
        (n, freed)
    }

    pub fn oldest(&self) -> Option<i64> {
        if let Some(f) = self.files().first() {
            if let Ok(fh) = File::open(f) {
                if let Some(Ok(line)) = BufReader::new(fh).lines().next() {
                    if let Ok(b) = serde_json::from_str::<Bucket>(&line) {
                        return Some(b.t0);
                    }
                }
            }
        }
        self.mem.front().map(|b| b.t0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(1_795_384_601_413 / 86_400_000), (2026, 11, 22));
    }
}

#[cfg(test)]
mod coarse_tests {
    use super::*;

    fn sums(v: &[Bucket]) -> (u64, i64, f64, f64, u64, u64, f64, f64, u64, i64) {
        let mut s = (0u64, 0i64, 0f64, 0f64, 0u64, 0u64, 0f64, 0f64, 0u64, 0i64);
        for b in v {
            s.0 += b.span;
            s.1 += b.cc_uah;
            s.2 += b.cpu_mas + b.base_mas + b.scr_mas;
            s.3 += b.procs.iter().map(|p| p.e).sum::<f64>();
            s.4 += b.ws.iter().map(|w| w.wk).sum::<u64>();
            s.5 += b.freq.iter().flatten().sum::<u64>();
            s.6 += b.procs.iter().flat_map(|p| &p.th).map(|t| t.e).sum::<f64>();
            s.7 += b.cur_mas;
            s.8 += b.sok;
            s.9 += b.lvl0 as i64 - b.lvl1 as i64;
        }
        s
    }

    fn bucket(t0: i64, scr: bool, cc: i64, procs: &[(&str, f64)]) -> Bucket {
        Bucket {
            t0,
            t1: t0 + 60_000,
            span: 60_000,
            awake: 60_000,
            scr,
            cc_ok: true,
            cc_uah: cc,
            ticks: 12,
            lvl0: 50,
            lvl1: 50,
            freq: vec![vec![1, 2], vec![3]],
            procs: procs
                .iter()
                .map(|(n, e)| ProcRec { uid: 1, n: (*n).into(), t: 10, e: *e, th: vec![ThrRec { n: "a".into(), t: 10, e: *e }], ..Default::default() })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn coarsen_keeps_sums_and_splits_states() {
        let t = 1_795_809_600_000; // кратно 15 мин
        let mut v: Vec<Bucket> = (0..20).map(|i| bucket(t + i * 60_000, i >= 10, 1000, &[("x", 1.0), ("y", 2.0)])).collect();
        v[3].lvl1 = 49;
        v[4].lvl0 = 49;
        let before = sums(&v);
        let c = coarsen(v);
        // экран сменился на 10-й минуте, окно 15 мин кончилось на 15-й → 3 куска
        assert_eq!(c.len(), 3);
        assert_eq!(c[0].t1 - c[0].t0, 10 * 60_000);
        assert!(!c[0].scr && c[1].scr && c[2].scr);
        let after = sums(&c);
        assert_eq!(before.0, after.0);
        assert_eq!(before.1, after.1);
        assert!((before.3 - after.3).abs() < 1e-6);
        assert_eq!(before.5, after.5);
        assert_eq!(before.9, after.9);
        assert_eq!(c[0].procs.len(), 2);
    }

    /// Настоящий день с телефона: ZHOR_DAY=путь/к/ДАТА.jsonl cargo test real_day -- --nocapture
    #[test]
    fn real_day() {
        let Ok(p) = std::env::var("ZHOR_DAY") else { return };
        let t = std::time::Instant::now();
        let v = read_buckets(std::path::Path::new(&p));
        let read_fine = t.elapsed();
        let before = sums(&v);
        let n = v.len();
        let c = coarsen(v);
        let after = sums(&c);
        let text: String = c.iter().map(|b| serde_json::to_string(b).unwrap() + "\n").collect();
        let tmp = std::env::temp_dir().join("zhor-coarse-test.jsonl");
        std::fs::write(&tmp, &text).unwrap();
        let t = std::time::Instant::now();
        let c2 = read_buckets(&tmp);
        let read_coarse = t.elapsed();
        println!("корзин {n} → {}; файл {} МБ; чтение минутных {read_fine:?}, сжатых {read_coarse:?}", c.len(), text.len() / 1_000_000);
        println!("до    {before:?}\nпосле {after:?}");
        assert_eq!(c2.len(), c.len());
        assert_eq!(before.0, after.0);
        assert_eq!(before.1, after.1);
        assert_eq!(before.4, after.4);
        assert_eq!(before.5, after.5);
        assert_eq!(before.8, after.8);
        assert_eq!(before.9, after.9);
        assert!((before.2 - after.2).abs() < 1e-3 * before.2.max(1.0));
        assert!((before.3 - after.3).abs() < 1e-3 * before.3.max(1.0));
        assert!((before.6 - after.6).abs() < 1e-3 * before.6.max(1.0));
        assert!((before.7 - after.7).abs() < 1e-3 * before.7.max(1.0));
    }
}

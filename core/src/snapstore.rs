//! Системные снимки batterystats: целиком — на диске (snaps.jsonl), в памяти — время и место строки
//! в файле, последний снимок и пара недавно прочитанных.
//!
//! Снимок ~0,6 МБ JSON (~2–3 МБ в памяти), снимаются раз в час и на каждой смене экрана — за 3 дня
//! их ~270. До 0.8.5 все они жили в памяти: ~800 МБ, почти всё в zram. А отчёту и сторожу каждый раз
//! нужны 2–3 снимка, выбранные по времени, — их и читаем с диска (миллисекунды).

use crate::sys::SysSnap;
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// сколько суток снимков держит ядро
pub const KEEP_MS: i64 = 3 * 86_400_000;
/// столько прочитанных с диска снимков держим под рукой (база сторожа + начало окна отчёта)
const CACHE: usize = 2;

/// Снимки по порядку записи; доступ по номеру. Реализуют хранилище ядра и список в памяти (тесты, CLI).
pub trait Snaps {
    fn len(&self) -> usize;
    /// время i-го снимка — без чтения с диска
    fn t(&self, i: usize) -> i64;
    /// есть ли в снимке разбор работы system_server (binder/looper) — тоже без чтения с диска
    fn has_work(&self, i: usize) -> bool;
    /// i-й снимок; None — не прочитался (файл подменили, испортили)
    fn get(&self, i: usize) -> Option<SnapRef<'_>>;
}

pub enum SnapRef<'a> {
    Borrowed(&'a SysSnap),
    Shared(Arc<SysSnap>),
}

impl Deref for SnapRef<'_> {
    type Target = SysSnap;
    fn deref(&self) -> &SysSnap {
        match self {
            SnapRef::Borrowed(s) => s,
            SnapRef::Shared(s) => s,
        }
    }
}

/// Снимки, уже лежащие в памяти.
pub struct List<'a>(pub &'a [&'a SysSnap]);

impl Snaps for List<'_> {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn t(&self, i: usize) -> i64 {
        self.0[i].t
    }
    fn has_work(&self, i: usize) -> bool {
        has_work(self.0[i])
    }
    fn get(&self, i: usize) -> Option<SnapRef<'_>> {
        self.0.get(i).map(|s| SnapRef::Borrowed(s))
    }
}

enum Loc {
    /// строка в snaps.jsonl: смещение и длина без перевода строки
    File { off: u64, len: u32 },
    /// не записался (диск полон и т. п.) — держим в памяти, как раньше
    Mem(Arc<SysSnap>),
}

struct Meta {
    t: i64,
    work: bool,
    loc: Loc,
}

fn has_work(s: &SysSnap) -> bool {
    !s.work.binder_start.is_empty()
}

pub struct SnapStore {
    path: PathBuf,
    idx: VecDeque<Meta>,
    last: Option<Arc<SysSnap>>,
    /// (смещение в файле, снимок), свежий — в конце
    cache: Mutex<Vec<(u64, Arc<SysSnap>)>>,
}

impl SnapStore {
    pub fn new(path: PathBuf) -> Self {
        SnapStore { path, idx: VecDeque::new(), last: None, cache: Mutex::new(Vec::new()) }
    }

    pub fn len(&self) -> usize {
        self.idx.len()
    }

    /// Последний записанный снимок (всегда в памяти).
    pub fn last(&self) -> Option<&SysSnap> {
        self.last.as_deref()
    }

    /// Прочитать индекс из файла, оставив снимки не старше `cut`. Устаревшие и битые строки
    /// вычищаются из файла (через временный файл; если переписать не вышло — файл остаётся как был).
    pub fn load(&mut self, cut: i64) {
        self.idx.clear();
        self.last = None;
        self.cache.lock().unwrap().clear();
        let Ok(f) = File::open(&self.path) else { return };
        let mut r = BufReader::with_capacity(1 << 16, f);
        // (t, смещение, длина) годных строк; признак разбора system — отдельно (он не меняется при переписи)
        let mut kept: Vec<(i64, u64, u32)> = Vec::new();
        let mut work: Vec<bool> = Vec::new();
        let mut last: Option<SysSnap> = None;
        let (mut pos, mut dirty, mut line) = (0u64, false, String::new());
        loop {
            line.clear();
            let n = match r.read_line(&mut line) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => {
                    // нечитаемый хвост (не UTF-8 и т. п.) — дальше не идём, файл перепишем
                    dirty = true;
                    break;
                }
            };
            let body = line.strip_suffix('\n');
            // строка без перевода строки в конце файла — запись оборвалась; дописанное следом слиплось бы с ней
            dirty |= body.is_none();
            let body = body.unwrap_or(&line);
            match serde_json::from_str::<SysSnap>(body) {
                Ok(s) if s.t >= cut && body.len() <= u32::MAX as usize => {
                    kept.push((s.t, pos, body.len() as u32));
                    work.push(has_work(&s));
                    last = Some(s);
                }
                _ => dirty = true,
            }
            pos += n as u64;
        }
        if dirty {
            if let Some(moved) = self.rewrite(&kept) {
                kept = moved;
            }
        }
        self.idx = kept.into_iter().zip(work).map(|((t, off, len), work)| Meta { t, work, loc: Loc::File { off, len } }).collect();
        self.last = last.map(Arc::new);
    }

    /// Переписать файл только годными строками. → новые места строк, None — не вышло (файл не тронут).
    fn rewrite(&self, kept: &[(i64, u64, u32)]) -> Option<Vec<(i64, u64, u32)>> {
        let tmp = self.path.with_extension("jsonl.tmp");
        let res = (|| -> std::io::Result<Vec<(i64, u64, u32)>> {
            let mut src = File::open(&self.path)?;
            let mut out = std::io::BufWriter::new(File::create(&tmp)?);
            let (mut moved, mut pos, mut buf) = (Vec::with_capacity(kept.len()), 0u64, Vec::new());
            for &(t, off, len) in kept {
                buf.resize(len as usize, 0);
                src.seek(SeekFrom::Start(off))?;
                src.read_exact(&mut buf)?;
                out.write_all(&buf)?;
                out.write_all(b"\n")?;
                moved.push((t, pos, len));
                pos += len as u64 + 1;
            }
            out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
            std::fs::rename(&tmp, &self.path)?;
            Ok(moved)
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res.ok()
    }

    /// Дописать снимок в файл и индекс; выкинуть из индекса старше `cut`.
    pub fn push(&mut self, s: SysSnap, cut: i64) {
        let (t, work) = (s.t, has_work(&s));
        let s = Arc::new(s);
        let loc = self.append(&s).unwrap_or_else(|| Loc::Mem(s.clone()));
        self.idx.push_back(Meta { t, work, loc });
        self.last = Some(s);
        while self.idx.front().is_some_and(|m| m.t < cut) {
            self.idx.pop_front();
        }
    }

    fn append(&self, s: &SysSnap) -> Option<Loc> {
        let mut line = serde_json::to_string(s).ok()?;
        if line.len() > u32::MAX as usize {
            return None;
        }
        let len = line.len() as u32;
        line.push('\n');
        let mut f = OpenOptions::new().create(true).append(true).open(&self.path).ok()?;
        let off = f.metadata().ok()?.len();
        if f.write_all(line.as_bytes()).is_err() {
            // обрывок строки склеил бы её со следующей — откатываем
            let _ = f.set_len(off);
            return None;
        }
        Some(Loc::File { off, len })
    }

    /// Прочитать i-й снимок с диска, мимо кэша (выгрузка всех снимков за период).
    pub fn get_uncached(&self, i: usize) -> Option<SnapRef<'_>> {
        let m = self.idx.get(i)?;
        match &m.loc {
            Loc::Mem(s) => Some(SnapRef::Shared(s.clone())),
            Loc::File { off, len } => self.read_at(*off, *len, m.t).map(|s| SnapRef::Shared(Arc::new(s))),
        }
    }

    fn read_at(&self, off: u64, len: u32, t: i64) -> Option<SysSnap> {
        let mut f = File::open(&self.path).ok()?;
        f.seek(SeekFrom::Start(off)).ok()?;
        let mut buf = vec![0u8; len as usize];
        f.read_exact(&mut buf).ok()?;
        // файл могли подменить (очистка, копия с другого телефона): чужая строка — не наш снимок
        serde_json::from_slice::<SysSnap>(&buf).ok().filter(|s| s.t == t)
    }
}

impl Snaps for SnapStore {
    fn len(&self) -> usize {
        self.idx.len()
    }

    fn t(&self, i: usize) -> i64 {
        self.idx[i].t
    }

    fn has_work(&self, i: usize) -> bool {
        self.idx[i].work
    }

    fn get(&self, i: usize) -> Option<SnapRef<'_>> {
        let m = self.idx.get(i)?;
        let (off, len) = match &m.loc {
            Loc::Mem(s) => return Some(SnapRef::Shared(s.clone())),
            Loc::File { off, len } => (*off, *len),
        };
        if i + 1 == self.idx.len() {
            if let Some(l) = self.last.as_ref().filter(|l| l.t == m.t) {
                return Some(SnapRef::Shared(l.clone()));
            }
        }
        let mut c = self.cache.lock().unwrap();
        if let Some(p) = c.iter().position(|(o, _)| *o == off) {
            let e = c.remove(p);
            let s = e.1.clone();
            c.push(e);
            return Some(SnapRef::Shared(s));
        }
        let s = Arc::new(self.read_at(off, len, m.t)?);
        if c.len() >= CACHE {
            c.remove(0);
        }
        c.push((off, s.clone()));
        Some(SnapRef::Shared(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(t: i64) -> SysSnap {
        let mut s = SysSnap { t, ..Default::default() };
        s.checkin.uid_pkgs.insert(10_000 + t as u32, vec![format!("pkg.{t}")]);
        s
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zhor-snapstore-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.join("snaps.jsonl")
    }

    fn pkg(s: &SysSnap) -> String {
        s.checkin.uid_pkgs.values().next().unwrap()[0].clone()
    }

    #[test]
    fn push_get_reload() {
        let p = dir("push");
        let mut st = SnapStore::new(p.clone());
        for t in 1..=5 {
            st.push(snap(t), 0);
        }
        assert_eq!(st.len(), 5);
        assert_eq!(st.last().unwrap().t, 5);
        for i in 0..5 {
            assert_eq!(pkg(&st.get(i).unwrap()), format!("pkg.{}", i + 1));
        }
        // повторно — из кэша, то же самое
        assert_eq!(st.get(1).unwrap().t, 2);
        let mut st2 = SnapStore::new(p.clone());
        st2.load(3);
        assert_eq!((st2.len(), st2.t(0), st2.last().unwrap().t), (3, 3, 5));
        assert_eq!(pkg(&st2.get(0).unwrap()), "pkg.3");
        // устаревшие вычищены из файла, новые дописываются после
        assert_eq!(std::fs::read_to_string(&p).unwrap().lines().count(), 3);
        st2.push(snap(6), 3);
        assert_eq!(pkg(&st2.get(3).unwrap()), "pkg.6");
        assert_eq!(st2.get_uncached(1).unwrap().t, 4);
    }

    #[test]
    fn work_flag_indexed() {
        let p = dir("work");
        let mut st = SnapStore::new(p.clone());
        let mut w = snap(2);
        w.work.binder_start = "2026-12-01 08:00:00".into();
        st.push(snap(1), 0);
        st.push(w, 0);
        assert_eq!((st.has_work(0), st.has_work(1)), (false, true));
        let mut st2 = SnapStore::new(p);
        st2.load(0);
        assert_eq!((st2.has_work(0), st2.has_work(1)), (false, true));
    }

    #[test]
    fn push_trims_old_from_index() {
        let mut st = SnapStore::new(dir("trim"));
        for t in 1..=4 {
            st.push(snap(t), t - 1);
        }
        // cut = 3 на последнем шаге
        assert_eq!((st.len(), st.t(0)), (2, 3));
        assert_eq!(st.get(0).unwrap().t, 3);
    }

    #[test]
    fn torn_and_broken_lines_dropped() {
        let p = dir("torn");
        let a = serde_json::to_string(&snap(1)).unwrap();
        let b = serde_json::to_string(&snap(2)).unwrap();
        // битая строка в середине и оборванная запись в конце
        std::fs::write(&p, format!("{a}\n{{\"t\":\n{b}\n{}", &a[..a.len() / 2])).unwrap();
        let mut st = SnapStore::new(p.clone());
        st.load(0);
        assert_eq!(st.len(), 2);
        assert_eq!(pkg(&st.get(1).unwrap()), "pkg.2");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), format!("{a}\n{b}\n"));
        st.push(snap(3), 0);
        let mut st2 = SnapStore::new(p);
        st2.load(0);
        assert_eq!(st2.len(), 3);
        assert_eq!(pkg(&st2.get(2).unwrap()), "pkg.3");
    }

    #[test]
    fn replaced_file_is_not_misread() {
        let p = dir("replaced");
        let mut st = SnapStore::new(p.clone());
        for t in 1..=3 {
            st.push(snap(t), 0);
        }
        std::fs::write(&p, "").unwrap();
        assert!(st.get(0).is_none());
        // последний — из памяти
        assert_eq!(st.get(2).unwrap().t, 3);
    }

    #[test]
    fn missing_file_kept_in_memory() {
        let p = dir("nodir").parent().unwrap().join("нет/snaps.jsonl");
        let mut st = SnapStore::new(p);
        st.push(snap(1), 0);
        st.push(snap(2), 0);
        assert_eq!(pkg(&st.get(0).unwrap()), "pkg.1");
    }
}

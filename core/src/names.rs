//! Общие имена процессов и потоков.
//!
//! Минутная корзина хранит ~100 процессов и ~500 потоков, и одни и те же имена повторяются каждую
//! минуту: за 3 дня в памяти — миллионы одинаковых строк. `Name` — одна копия строки на всех
//! (Arc<str> из общего пула), в JSON — обычная строка: формат файлов не меняется.
//!
//! В пул имя попадает, когда корзина закрывается (раз в минуту) или читается с диска — не на каждом
//! такте. Имена, которыми больше никто не пользуется, пул выбрасывает сам, когда вырастает вдвое.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Borrow;
use std::collections::HashSet;
use std::fmt;
use std::ops::Deref;
use std::sync::{Arc, Mutex};

#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Name(Arc<str>);

struct Pool {
    set: HashSet<Arc<str>>,
    /// при таком размере — чистка неиспользуемых
    next_gc: usize,
}

static POOL: Mutex<Option<Pool>> = Mutex::new(None);
const GC_MIN: usize = 4096;

impl Name {
    pub fn new(s: &str) -> Name {
        let mut g = POOL.lock().unwrap_or_else(|e| e.into_inner());
        let p = g.get_or_insert_with(|| Pool { set: HashSet::new(), next_gc: GC_MIN });
        if let Some(a) = p.set.get(s) {
            return Name(a.clone());
        }
        let a: Arc<str> = Arc::from(s);
        p.set.insert(a.clone());
        if p.set.len() >= p.next_gc {
            // держит только пул — имя больше нигде не нужно
            p.set.retain(|x| Arc::strong_count(x) > 1);
            p.next_gc = (p.set.len() * 2).max(GC_MIN);
        }
        Name(a)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// (имён в пуле, их байт) — для статуса и замеров
    pub fn pool_stats() -> (usize, usize) {
        let g = POOL.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().map(|p| (p.set.len(), p.set.iter().map(|s| s.len()).sum())).unwrap_or((0, 0))
    }
}

impl Default for Name {
    fn default() -> Self {
        Name::new("")
    }
}

impl Deref for Name {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for Name {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for Name {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&*self.0, f)
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl From<&str> for Name {
    fn from(s: &str) -> Self {
        Name::new(s)
    }
}

impl From<String> for Name {
    fn from(s: String) -> Self {
        Name::new(&s)
    }
}

impl From<&String> for Name {
    fn from(s: &String) -> Self {
        Name::new(s)
    }
}

impl From<Name> for String {
    fn from(n: Name) -> Self {
        n.0.to_string()
    }
}

impl PartialEq<str> for Name {
    fn eq(&self, o: &str) -> bool {
        &*self.0 == o
    }
}

impl PartialEq<&str> for Name {
    fn eq(&self, o: &&str) -> bool {
        &*self.0 == *o
    }
}

impl PartialEq<String> for Name {
    fn eq(&self, o: &String) -> bool {
        *self.0 == **o
    }
}

impl Serialize for Name {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Name {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = Name;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("строка")
            }
            // без промежуточной String: имя уже в пуле — ничего не выделяется
            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Name, E> {
                Ok(Name::new(s))
            }
        }
        d.deserialize_str(V)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_and_json_compatible() {
        let a = Name::new("surfaceflinger");
        let b: Name = serde_json::from_str("\"surfaceflinger\"").unwrap();
        assert!(Arc::ptr_eq(&a.0, &b.0));
        assert_eq!(serde_json::to_string(&b).unwrap(), "\"surfaceflinger\"");
        // экранированное — тоже
        let c: Name = serde_json::from_str("\"a\\\"b\"").unwrap();
        assert_eq!(c, "a\"b");
        assert_eq!(format!("{a} {a:?}"), "surfaceflinger \"surfaceflinger\"");
    }

    #[test]
    fn unused_names_collected() {
        let keep = Name::new("zhor-test-keep");
        for i in 0..(GC_MIN * 3) {
            Name::new(&format!("zhor-test-tmp-{i}"));
        }
        let (n, _) = Name::pool_stats();
        assert!(n < GC_MIN * 3, "пул не чистится: {n}");
        // живое имя пережило чистку и осталось общим
        assert!(Arc::ptr_eq(&keep.0, &Name::new("zhor-test-keep").0));
    }
}

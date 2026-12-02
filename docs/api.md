# API ядра zhord

Приложение говорит с ядром через root-оболочку: `/data/adb/zhor/bin/zhord query '<json>'`
(см. `android/.../Core.kt`). Запрос — одна строка JSON с полем `cmd`, ответ — один JSON
(или текст у `report_text`). Ошибка — `{"error": "..."}`.

Пометки **(0.3)**, **(0.4)**, **(0.5)**, **(0.6)**, **(0.7)** — с какой версии ядра есть поле или команда. Разбирать их
необязательными (`opt*` с умолчаниями): старое ядро их не отдаёт.

Доступ: сокет принимает только root (проверка SO_PEERCRED) — приложение ходит через `su`.

## Команды

### `status` / `ping`
```json
{"ok":true,"version":"0.3.0","build":1795394350,"pid":12390,"started":1795391820774,
 "profile":"dumpsys batterystats --power-profile","clusters":2,"buckets":52,"snaps":11,
 "scan_cost_us":31383,"interval_ms":5000,"cpu_total_us":3658530,
 "cost":{"cpu_us":28732,"cpu_scan_us":27688,"cpu_sensors_us":875,"total_us":31383,"procs_us":28779,
         "wakeup_sources_us":0,"hosts_us":0,"procs":254,"skipped_idle":923,"threads":1076,"tis_reads":231},
 "dir":"/data/adb/zhor","oldest":1795389376598,
 "hist":{"events_mem":97945,"mem_bytes":4244520,"covered_from":ms,"android_from":ms,"android_to":ms,"cost_ms":209}}
```
`hist` **(0.4)** — история событий Android: событий в памяти и сколько они занимают, с какого момента есть
история (`covered_from`, вместе с диском), какой отрезок держит сейчас сам Android (`android_from…android_to`,
~45 ч) и сколько заняли разбор и запись при последнем снимке (`cost_ms`). `null` — ещё не было снимка.

Цена самого профилировщика:
- `cost.cpu_us` — процессорное время последнего шага (настоящая цена; `total_us` — настенное, оно больше,
  потому что демон работает с низким приоритетом и его вытесняют); `cpu_total_us` — CPU на шаги с запуска.
- `procs` / `skipped_idle` — сколько процессов прочитано / пропущено как простаивающие (их читают раз в 6 шагов);
  `threads`, `tis_reads` — сколько потоков разобрано (каждый процесс раз в ~30 с), `interval_ms` — текущий шаг.
- Энергию самого ядра лучше показывать из отчёта: процесс `zhord` (uid 0) в `apps[kind=kernel].processes` —
  на Xiaomi 15 Ultra при включённом экране ~2 мА, ~0.3–0.4 % расхода.

### `live`
```json
{"battery":{"draw_ma":582.0,"voltage_mv":4123.0,"charge_uah":4100000,"level":86,"temp_c":28.2,
            "status":"Discharging","plugged":false},
 "screen":{"on":true,"bright":0.42},
 "series":[{"t":ms,"dt_ms":5003,"draw_ma":..,"voltage_mv":..,"level":..,"screen":true,"plugged":false,
            "model_ma":..,"cpu_ma":..,"top":[[uid,"process name",ma],...]}],   // до 180 точек, top до 10
 "scan_cost_us":..}
```
`draw_ma` > 0 — разряд, < 0 — заряд. Ядро шагает раз в 5 с при включённом экране, раз в 20 с
бодрствования при выключенном (во сне телефона не тикает). Каждый запрос `live` включает «живой режим»
на 15 с: ядро шагает раз в 2 с. Опрашивать `live` раз в 2–3 с, пока экран «Сейчас» открыт, и перестать при уходе с него.

### `report` (и `report_text` — то же текстом для CLI)
Параметры: `range` — `since_unplug` | `screen_off` | `charge` | `1h` `3h` `6h` `12h` `24h` `48h` | `all`;
или `from`/`to` (мс, настенное время) — **любой отрезок, например кусок графика**;
`fresh: true` — перед отчётом снять свежий снимок batterystats (~1–3 с, только когда пользователь
явно обновляет); `uid` — оставить одно приложение; `max_apps`; `history` **(0.8.4)** — класть ли `history`
(по умолчанию — только при `from`/`to` или `uid`: сводке по `range` она не нужна и стоит секунды на неделе данных).
Отчёт длиннее 30 ч по закрытым дням считается по сжатым корзинам (buckets/coarse/, куски до 15 мин одного
состояния): суммы те же, точки ленты не мельче 15 мин.

```text
{
 "label": "с отключения зарядки", "from": ms, "to": ms, "generated": ms,
 "recorded_from": ms,          // с какого момента в интервале есть записи ядра (процессы/потоки/ток)
 "device": {"profile": "...", "battery_full_mah": "4737", "battery_design_mah": "5410", "scan_cost_us": "..."},
 "totals": {
   "span_ms","awake_ms","suspend_ms","screen_on_ms","screen_off_ms","screen_off_suspend_ms","plugged_ms",
                              // (0.6) screen_on/screen_off/screen_off_suspend — только без зарядки:
                              // screen_on_ms + screen_off_ms + plugged_ms = span_ms
   "measured_mah",            // по кулоновскому счётчику, только без зарядки — ФАКТ
   "measured_avg_ma","measured_screen_on_ma","measured_screen_off_ma","measured_source",
   "model_cpu_mah","model_cpu_idle_mah","model_screen_mah","model_total_mah",   // МОДЕЛЬ
   "other_mah",               // факт − модель: радио, Wi-Fi, GPS, GPU, периферия
   "level_start","level_end","pct_per_hour","pct_per_hour_screen_off",
   "deep_sleep_pct",          // доля времени с выкл. экраном, проведённая в suspend (норма > 90)
   "suspends","suspend_fails","gpu_busy_pct"
 },
 "apps": [ {
   "uid", "label", "packages": [..], "kind": "app|system|kernel|isolated",
   "mah",                     // итог: CPU (ядро) + прочие компоненты из модели Android
   "cpu_ms","cpu_mah","cpu_mah_screen_off",
   "components": {"screen":..,"gnss":..,"mobile_radio":..,"wifi":..,"audio":..,"video":..,"camera":..,
                  "sensors":..,"wakelock":..,"bluetooth":..,"flashlight":..,"cpu":..},   // мА·ч, модель Android
   "component_ms": {...}, "states": {"fg":..,"bg":..,"fgs":..,"cached":..}, "sys_mah",
   "processes": [ {"name","uid","cpu_ms","mah","mah_screen_off","starts","explain",
                   "isolated": bool, "host_uid"?,           // (0.3) изолированный процесс; host_uid — если отнесён к хозяину
                   // имя рендера у хозяина: "WebView: sandboxed_process0 [uid 99076]"
                   "threads": [{"name","cpu_ms","mah","explain"}] } ],
   "wakelocks"|"alarms"|"jobs"|"syncs"|"sensors"|"native_wakelocks": [{"name","count","ms","explain"}],
   "net": {"mobile_rx","mobile_tx","wifi_rx","wifi_tx","mobile_bg_rx","mobile_bg_tx","wifi_bg_rx","wifi_bg_tx",
           "mobile_active_ms","mobile_active_count","mobile_wakeups","wifi_wakeups"} | null,
   "gpu_ms","crashes","anrs",
   "why": ["готовые фразы по убыванию веса"]
 } ],
 "kernel": {
   "wakeup_sources": [{"name","wakeups","activations","held_ms","prevent_suspend_ms","explain"}],
   "resume_reasons"|"wakeup_reasons"|"kernel_wakelocks"|"native_wakelocks"|"suspend_abort_reasons":
       [{"name","count","ms","explain"}]
 },
 "clusters": [{"policy","cpus":[..],"cpu_ms","mah","residency":[[khz, ms],..]}],
 "timeline": [ {"t0","t1","screen","plugged","level","meas_ma","model_ma","cpu_ma","awake_pct","top",
                "tops": [{"uid","label","ma"}],            // (0.3) топ-3 потребителя CPU отрезка, средний мА (по приложению-хозяину)
                "suspend_pct",                               // (0.3) доля отрезка в глубоком сне
                "app_ma", "app_top"} ],                      // (0.4) только при uid: CPU приложения в точке, мА, и его самый затратный процесс
 // точка = склейка соседних корзин одного состояния; до ~240 точек на интервал. Для деталей точки —
 // report c from=t0, to=t1 (полная разбивка этого отрезка).
 "sys": {"actual_mah","from","to","exact","note","global":{comp: mah},"global_ms":{..},
         "computed_mah","doze_ms","partial_wakelock_ms","mobile_radio_active_ms"} | null,
 "insights": [ {"level": "bad|warn|info|good", "title", "text",           // (0.3) выводы ядра, уже по-русски
                "uid": 10123?, "section": "sleep|apps|kernel|cpu|battery"} ],
 // uid есть — вывод про приложение (открыть его карточку); section — куда вести кнопкой «подробнее».
 // Пороги: глубокий сон ≥90 good / ≥70 warn / иначе bad (если экран выкл ≥10 мин);
 // разряд в покое <1 %/ч good / ≤3 warn / иначе bad (если ≥30 мин); пробуждений >120/ч warn, >600/ч bad.
 "notes": ["..."], "events": [{"t","kind":"screen_on|screen_off|plug|unplug|start","level"}],
 "history": {...} | отсутствует                               // (0.4) история событий Android, см. ниже
}
```

#### `history` (0.4) — история событий Android за окно

Источник — строки `9,h,…` в `dumpsys batterystats -c` (тот же вывод, что для снимков, лишнего вызова нет).
Android держит ~45 ч (буфер 4 МБ), ядро хранит дольше в `hist/` (по `keep_days`). Точность — миллисекунды.
С `uid` — только это приложение (плюс дорожки телефона для контекста), без `uid` — весь телефон.
```text
"history": {
  "from": ms, "to": ms,          // с какого момента в окне есть история (раньше — note)
  "uid": 10358?,
  "lanes": [ {"kind","label","global": bool,"count","ms",          // ms — время в окне, пересечения склеены
              "spans": [[t0, t1, событий], ...]} ],                 // соседние ближе ~1/400 окна склеены, ≤ ~400
  "items": [ {"kind","label","name","uid"?,"app"?,                  // сводка по (вид, приложение, тег)
              "count","ms","max_ms","last"} ],                     // last — начало последнего; ≤ 80 (uid) / 60
  "events": [ {"t0","t1","kind","uid"?,"app"?,"name","open"?} ],   // отдельные события: при uid — всегда,
  "events_total": n,                                               //   без uid — если окно ≤ 3 ч; ≤ 400/300 самых длинных
  "notes": ["История событий Android есть с …"]
}
```
Виды (`kind`). Приложения: `top` (на экране), `fg` (передний план), `job`, `sync`, `wakelock` — **не каждый
wakelock**, а отрезок «телефон держат wakelock'и», приписанный тому, кто взял первым (в истории Android они строго
чередуются); `longwake` (wakelock > 1 мин, отметка Android ставится через минуту после захвата), `tmpwhitelist`
(разрешён фон: высокоприоритетный пуш, будильник), `wakeupap` (входящий пакет разбудил процессор, мгновенное),
`screenwake`; только при `dumpsys batterystats enable full-history`: `wakelock_in` (каждый wakelock), `alarm`,
`proc`. Телефон (`global`): `running` (не спал), `screen`, `doze` (имя — light/full), `gps`, `mobile_radio`,
`wifi_scan`, `ble_scan`, `audio`, `video`, `camera`, `wake_reason` (причина пробуждения ядра, мгновенное).

Особенности Android 17 (Xiaomi): у пользователей ≠ 0 (второе пространство, двойные приложения) конец `tmpwhitelist`
не записывается — такие без конца дольше 10 мин ядро делает мгновенными. После аварийной перезагрузки (START без
SHUTDOWN) флаг `running` может не сбрасываться до ближайшего сброса статистики — это данные Android, не ошибка разбора.

Проверка разбора на любом телефоне: `zhord history-check [файл] [--top]` (без файла — сам вызывает dumpsys).

#### `system_work` (0.4) — за кого работает system

«Android OS (system)» (uid 1000) — это system_server, служба засыпания, композитор, SystemUI и HAL'ы.
system_server почти всё время работает **по заказу других**: приложения вызывают его службы (binder) и ставят
ему работу в очереди. Android сам ведёт выборочную статистику этого (`dumpsys binder_calls_stats`,
`dumpsys looper_stats`, каждый N-й вызов, ядро масштабирует). Ядро снимает её вместе со снимком batterystats
(~50 мс) и отдаёт разность за окно. Это та же энергия, что уже входит в «Android OS», — **не прибавлять** к
приложениям, а показывать как «из-за этого приложения система потратила ≈N мА·ч».
```text
"system_work": {
  "from": ms, "to": ms, "exact": bool, "note": "...",     // окно — между снимками со статистикой (note, если неточное)
  "binder_ms", "queue_ms",          // CPU system_server за окно: на вызовы приложений / в своих очередях, мс
  "own_ms",                         // очереди, работавшие за саму систему (без заказчика)
  "mas_per_cpu_ms",                 // цена 1 мс CPU system_server, мА·с (из записей ядра) — так считаются мА·ч
  "mah_total",                      // ≈мА·ч всей этой работы
  "callers": [ {"uid","label","packages","kind",
                "binder_ms","queue_ms","cpu_ms",   // вызовы + работа очередей от его имени
                "mah","share",                      // ≈мА·ч и доля от binder_ms+queue_ms (0..1)
                "calls",                            // число вызовов
                "top_calls": [{"call":"AccountManagerService#getUserData","cpu_ms","calls","explain"?}] } ],  // ≤ 40
  "queues": [ {"thread":"UMMS-NormalFileReclaim","cpu_ms","share","explain"?,
               "top": [{"handler","message","cpu_ms","count"}]} ],                                         // ≤ 20
  "a11y": ["com.miui.screenshot/...ScreenshotAccessibilityService"]   // включённые спецвозможности
}
```
У каждого приложения в `apps[]` (если оно нагружало систему): `system_ms`, `system_mah`, `system_calls` (≤ 8,
формат как `top_calls`) и строка в `why` («Нагружал систему: …»). У «Android OS» первая строка `why` — кто его
загружает. Выводы: «Нагружает систему: X» (доля ≥ 10 % и ≥ 1 мА·ч или ≥ 10 мА·ч) и «Спецвозможности нагружают
систему» (включена служба и события спецвозможностей ≥ 20 с CPU). Uid 1000 в `callers` — сама система
(SystemUI и др.), uid 0 — нативные демоны (netd и т. п.).

Типичная картина: сервисы Google Play опрашивают аккаунты (`AccountManagerService#getUserData`, десятки тысяч
вызовов в сутки); VPN-клиент со счётчиком скорости обновляет уведомление каждую секунду
(`NotificationManagerService#enqueueNotificationWithTag` + работа очереди уведомлений); включённая служба
спецвозможностей заставляет все приложения слать `sendAccessibilityEvent`; на Xiaomi заметны очереди UMMS
(освобождение памяти) и PowerStrategyMode.

Как читать (для подсказок в UI):
- **Факт** (`measured_*`) — кулоновский счётчик батареи, шаг ~1 мА·ч. **Модель** — оценка по
  коэффициентам производителя: CPU из времени потоков на каждой частоте, экран из яркости.
  `other_mah` — что модель не объясняет.
- `deep_sleep_pct` при выключенном экране: > 90 % — хорошо, 70–90 — так себе, < 70 — телефон не спит.
- `pct_per_hour_screen_off`: < 1 %/ч — хорошо, 1–3 — заметно, > 3 — что-то мешает спать.
- Компоненты приложений (`components`) — модель Android (batterystats) за окно между снимками;
  `cpu_mah` — модель ядра (точнее: по потокам и частотам). Окно системных данных — `sys.from…sys.to`.
- `recorded_from > from` — ядро не работало в начале интервала: процессы/потоки только с этого момента.

### `config` (0.3)
`{"cmd":"config"}` → текущие настройки; `{"cmd":"config","set":{...}}` → сохранить (в `/data/adb/zhor/config.json`, применяются сразу,
частичное обновление — можно одно поле), ответ — итоговые настройки:
```json
{"interval_on_ms":5000,"interval_off_ms":20000,"keep_days":10,"snap_every_min":60,"full_history":true,"hist_every_min":180}
```
Допустимые границы (ядро само зажимает): `interval_on_ms` 1000–60000, `interval_off_ms` 5000–600000,
`keep_days` 1–90, `snap_every_min` 10–1440, `hist_every_min` **(0.5)** 30–1440 (как часто читать полную историю
Android, если её никто не смотрит; при просмотре отчёта она и так подтягивается, если старше 5 мин). Цена: шаг сбора ~20–50 мс CPU; снимок ~0,6–0,7 с
CPU system_server (сводка `--proto` ~0,1 с + модель `--usage` ~0,35 с + мелкие дампы) и ~300 КБ на диске;
полная история (`-c --history`, ~0,4 с) — отдельно, по `hist_every_min` и при просмотре. Чаще 5 с / 20 с ставить не стоит.
`full_history` **(0.4)** — подробная история Android (`dumpsys batterystats enable full-history`): каждый wakelock
(`wakelock_in`), будильники (`alarm`) и процессы (`proc`) в `history`. Android сбрасывает опцию при перезагрузке, поэтому
ядро включает её заново перед каждым снимком, пока флаг стоит; при снятии флага — сразу `disable` (проверено: новые
`wake_lock_in` перестают появляться). Цена (замер на Xiaomi 15 Ultra): ~145 отдельных wakelock в минуту, событий
в 4–5 раз больше (~10 тыс./ч). Вывод `-c` не растёт (буфер Android фиксирован, 4 МБ), но его хватает примерно на 20 ч
вместо 45 — ядро читает историю раз в `hist_every_min` (3 ч) и при просмотре отчётов, этого хватает с запасом. В памяти ядро держит историю за 26 ч (≈ 10 МБ), старше — с диска.

**(0.6)** Сторож: `watch` (вкл/выкл, по умолчанию вкл) и пороги правил — `watch_sleep_pct` (50; глубокого сна меньше,
%), `watch_drain_pct_h` (3; разряд в покое больше, %/ч), `watch_wakeups_h` (600; один источник будит чаще, раз в час),
`watch_app_ma` (10; приложение в покое тратит на процессор больше, мА), `watch_hot_c` (40; батарея горячее, °C).
`0` — правило выключено, остальное ядро зажимает в разумные границы. `watch_mute` — ключи «не напоминать»; его меняет
команда `mute` (в том числе из уведомления), приложение в `set` его не шлёт, чтобы не затереть.

### Сторож (0.6)

Ядро раз в 5 мин на своём обычном шаге (то есть только пока телефон и так не спит) смотрит на текущий период
**покоя** — непрерывный хвост корзин с выключенным экраном и без зарядки — и проверяет правила:

| `rule` | когда | виновник в ключе |
|---|---|---|
| `no_sleep` | покой ≥ 30 мин, глубокий сон < `watch_sleep_pct` | — |
| `idle_drain` | покой ≥ 60 мин, разряд > `watch_drain_pct_h` (по счётчику и ёмкости) | — |
| `wakeups` | покой ≥ 30 мин, один источник будит > `watch_wakeups_h` раз/ч (и ≥ 50 раз) | имя без « #N» |
| `app_bg` | покой ≥ 60 мин, приложение тратит на CPU > `watch_app_ma` мА в среднем | uid |
| `hot` | покой ≥ 10 мин, батарея ≥ `watch_hot_c` все последние 10 мин | — |

Каждое правило срабатывает не больше раза за период (`id` = `ключ@начало периода`). Тревога пишется в `alerts.jsonl`
(14 дней) и уходит приложению явной рассылкой от root:
`cmd activity broadcast --user 0 --include-stopped-packages -a dev.niazlv.zhor.ALERT -n dev.niazlv.zhor/.AlertReceiver`
с extras `id rule key level title text pkg` (строки), `from to t` (long), `uid` (int). Приёмник не экспортирован —
достучаться может только root и система; уведомление показывает приложение. Проверено на Xiaomi 15 Ultra (HyperOS):
рассылка поднимает процесс приложения, если он не запущен. Цена проверки — до ~1 мс CPU.

- `{"cmd":"alerts","limit":100,"since":ms}` → `{"alerts":[{"id","t","rule","key","level":"warn|bad|info","title","text",
  "uid"?,"pkg"?,"from","to","sent"}],"watch":true,"mute":["wakeups:[timerfd]"],"last_eval":ms,"cost_us":..}` — новые первыми.
  `pkg` — пакет из текста, приложение подставляет вместо него подпись (только сам пакет, не имена процессов «пакет:процесс»).
  `from…to` — период покоя: «подробнее» = `report` с этим отрезком.
- `{"cmd":"alert_test"}` → `{"ok":true,"out":"…Broadcast completed: result=0"}` — проверочная тревога тем же путём.
- `{"cmd":"mute","key":"app_bg:10123","on":true}` → итоговые настройки. Ключ — `key` тревоги или просто `rule`.

CLI: `zhord alerts`, `zhord alert-test`, `zhord watch-check [--days N] [--fast]` — прогон правил по записанным корзинам
(только чтение, ничего не шлёт; `--fast` сокращает сроки в 5 раз, чтобы увидеть тексты на коротких записях).

### Действия и сравнение «до/после» (0.6)

- `{"cmd":"app_state","pkg":"com.app","uid":10123}` → `{"pkg","uid","bg":"allow|ignore|…","restricted":bool,
  "bucket":10,"bucket_name":"active|working_set|frequent|rare|restricted|never|exempted"}`. `bg` — appop
  `RUN_ANY_IN_BACKGROUND` (то же, что «Ограничено» в настройках батареи приложения), `bucket` — корзина ожидания.
- `{"cmd":"act","pkg","uid","action":"restrict|unrestrict|stop"}` → `{"ok","action":{"t","pkg","uid","action","ok","prev"},
  "state":{…как app_state}}`. `restrict`/`unrestrict` — `cmd appops set --user N <pkg> RUN_ANY_IN_BACKGROUND ignore|allow`
  (успех проверяется чтением режима), `stop` — `cmd activity force-stop`. Только приложения (uid ≥ 10000), не сам Жор и не
  `android`. Каждое действие пишется в `actions.jsonl` — от него считается «до/после».
- `{"cmd":"actions","uid"?}` → `{"actions":[…]}` — новые первыми, за `keep_days`.
- `{"cmd":"restricted"}` → `{"restricted":[{"pkg","uid","since","prev"}]}` — кого ограничил Жор и кто до сих пор ограничен:
  по журналу (первое «ограничить» серии хранит режим до Жора, `prev`; если фон был запрещён и до Жора — не наше) и по
  текущему режиму (поменяли с тех пор сами или переустановили приложение — не трогаем).
- `{"cmd":"revert_all"}` → `{"ok","reverted":[…],"failed":[…]}` — вернуть всем из `restricted` режим `prev`; каждый возврат
  пишется в журнал как `unrestrict`. CLI: `zhord restricted`, `zhord revert-all` — работают и без демона.

**Удаление приложения (0.6).** Ядро раз в минуту проверяет `/data/user_de/0/dev.niazlv.zhor`. Если приложение было
установлено (метка `app_seen` в каталоге данных), а потом пропало дольше чем на 10 минут, ядро делает `revert_all`, выключает
подробную историю Android (если она была включена), удаляет свой скрипт автозапуска `/data/adb/service.d/zhor.sh` (только если
в нём есть `zhord`) и останавливается. Записи в `/data/adb/zhor` остаются. Переустановка с другой подписью укладывается
в секунды и не считается. `ZHOR_UNINSTALL_GRACE_MS` в окружении демона меняет 10 минут — только для проверки.
- `{"cmd":"compare", …}` — сравнение двух отрезков **по покою** (экран выключен, без зарядки), приведённому к часу:
  - `"mode":"rest"` — два последних долгих периода покоя (≥ 2 ч, включения экрана короче 5 мин склеиваются, зарядка
    обрывает) из корзин в памяти (~3 дня); нет двух — `{"ok":false,"reason":"…","periods":[]}`;
  - `"mode":"action","t":ms` — «до» = до 48 ч перед `t`, «после» = с `t` до сейчас;
  - иначе `"a":{"from","to"},"b":{"from","to"}`.
  `uid` — ещё и это приложение. Ответ:
  ```text
  {"ok":true,"mode","uid","enough": bool,          // в каждом отрезке покоя ≥ min_off_ms (90 мин)
   "min_off_ms", "a": Win, "b": Win,
   "apps":[{"uid","label","kind","a_ma","b_ma"}],   // топ по CPU в покое из обоих отрезков, ≤ 12
   "periods":[[from,to],…], "notes":["…"]}
  Win = {"from","to","off_ms","deep_sleep_pct","pct_h","ma","mah","wakeups_h","suspends_h","fails_h","cpu_ma","temp_max",
         "app"?: {"uid","cpu_ma","cpu_mah","starts_h",            // ядро, только покой
                  "alarms_h","wakelock_min_h","jobs_h","mah_h"}}   // Android, весь отрезок (report с uid)
  ```

### Группы и профили (0.8)

Настройки — `modes.json` в каталоге данных:

```text
{"groups":[{"id":"keep","name":"Важное","members":[uid…]},       // keep — встроенная, профили её не трогают
           {"id":"banks","name":"Банки","members":[10123,1010123],   // uid с пользователем; приложение — в любом числе групп
            "packages":["com.miui.analytics"],                         // и пакеты по имени — во всех пространствах, в т. ч. uid 1000
            "components":["com.miui.securitycenter/io.appmetrica.analytics.internal.AppMetricaService"]}],  // компоненты
 "profiles":[{"id":"abroad","name":"За границей","on":true,
              "when":{"manual":false,"always":false,"saver":false,"below_pct":0,"abroad":true,
                      "night":false,"night_from":1380,"night_to":420},  // достаточно любого условия; минуты местного времени
              "rules":{"banks":"watch","promo":"hard","rest":"none"},     // id группы или rest («все остальные») → уровень
              "apps":{"10123":"bg"},                                      // своё правило приложения поверх групп
              "heavy_ma":5.0,"heavy_rx_h":2000,"idle_h":3}],              // «много ест»
 "home_country":"",                                                       // пусто — страна первой SIM
 "presets":["xiaomi_spy","xiaomi_opt","privacy","xiaomi_appmetrica"]}    // заготовки, которые уже добавлялись
```

- Уровни: `none` — не трогать; `watch` — только если много ест; `bg` — запрет фона (appop `RUN_ANY_IN_BACKGROUND`
  ignore); `hard` — запрет фона и `force-stop` при каждом выключении экрана (и снова раз в 30 мин, если поднялось);
  `nonet` — как `hard` и без сети; `disable` — `pm disable-user --user N <pkg>` (возврат — `pm enable --user N`).
  Системным пакетам с общим uid (1000) из `packages` доступно только `disable`; «все остальные» (`rest`) не может быть
  `nonet`/`disable` — это весь телефон.
- Компоненты (`components`, «пакет/класс»): только `disable` — `pm disable --user N pkg/класс` в каждом пространстве, где
  есть пакет, возврат `pm enable`; состояние читается из `dumpsys package <pkg>` (`disabledComponents` пользователя).
  Пакет при этом не трогается, даже защищённый. В журнале — `cdisable`/`cenable`, в ответе `modes` — `"components":[Restr]`.
  Заготовка `xiaomi_appmetrica` добавляет в группу `xiaomi_spy` Yandex AppMetrica внутри «Безопасности»
  (`AppMetricaService`, `PreloadInfoContentProvider`).
- «Без сети»: своя цепочка `zhor_out` в iptables и ip6tables, переход первым в `OUTPUT`, правило
  `-m owner --uid-owner <uid> -j REJECT` на копию приложения. `cmd connectivity set-package-networking-enabled`
  (FIREWALL_CHAIN_OEM_DENY_3) не подходит: берёт uid пакета только основного пользователя. После перезагрузки правил
  нет — ядро ставит заново, пока правило действует; пустая цепочка удаляется целиком.
- Заготовки (добавляются один раз, удалённая не возвращается): группа `xiaomi_spy` «Слежка и реклама Xiaomi»
  (com.miui.analytics, com.miui.msa.global, com.miui.misightservice, com.miui.bugreport, com.bsp.catchlog,
  com.xiaomi.mipicks, com.xiaomi.discover, com.xiaomi.glgm), группа `xiaomi_opt` «Xiaomi: по желанию» (joyose, xmsf,
  xmsfkeeper, aicr, aiservice — без правил) и профиль `privacy` «Приватность» (`xiaomi_spy` → `disable`), который сам
  не включается.
- Правило приложения в профиле: своё (`apps`) → самое мягкое из правил его групп, у которых в этом профиле правило есть
  (белый список сильнее чёрного) → `rest`. Между активными профилями — самое строгое. Группа `keep` и защищённые пакеты
  не трогаются никогда.
- Условия: `saver` — `settings get global low_power` = 1, `below_pct` — заряд не выше; оба — только не на зарядке.
  `abroad` — страна сети (`getprop gsm.operator.iso-country`, первая непустая; без сети — последняя известная) не равна
  домашней. Ядро читает их раз в минуту вне замка.
- `watch`: при выключенном экране раз в 5 мин по корзинам последних 30 мин покоя (нужно ≥ 20 мин): CPU приложения в
  фоне ≥ `heavy_ma` мА или входящих пакетов в час ≥ `heavy_rx_h` (корзины `net`), на экране не было ≥ `idle_h` (история
  Android должна покрывать этот срок), процесс жив → `force-stop` (`by:"watch"`), запрет фона до конца профиля, тревога
  `rule:"watch"` (ключ «не напоминать» `watch:<pkg>`).
- Остановка пропускается, если у приложения служба переднего плана типа музыка, звонок, навигация, подключённое
  устройство, камера, микрофон. Защищены: Жор, `android`, SystemUI, телефон, настройки, shell, Google Play и сервисы
  Google, сетевой стек, Bluetooth, NFC, держатели ролей HOME/SMS/DIALER/ASSISTANT, клавиатура, менеджеры root,
  `com.android.providers.*`, «Безопасность» Xiaomi (securitycenter, securitycore — держит второе пространство),
  com.lbe.security.miui, powerkeeper, удалённая SIM (uimremote*).
  VPN-клиенты (пакеты с `android.net.VpnService`) защищены мягко: правило «все остальные» их не трогает, но если пакет
  сами положили в группу или дали ему своё правило — оно действует (у GetApps есть VPN-служба «ускорителя игр»).
  Так же и предустановленные приложения (`pm list packages -s`): «все остальные» — это только ваши приложения, системные
  Google и производителя трогают лишь явные группы и свои правила.
- Выход приложения из-под правил (профиль выключился, правило сняли) возвращает всё, что ограничили профили
  (`unrestrict` с `by:"mode"`); если режим с тех пор поменяли без Жора — не трогает и пишет, что отпустил.
- `{"cmd":"modes","installed"?:true}` → `{"modes":{…},"state":{"active":[{"id","name","why":[…],"since"}],"saver",
  "country","home","abroad"},"effective":[{"uid","pkg"?,"level","profile","tripped"?}],"protected":[pkg…],
  "claims":[Restr],"disabled":[Restr],"nonet":[Restr],"log":[Action с by mode|watch],"packages":{"uid":[pkg…]},
  "present":{"pkg":[uid…]},"installed"?:{"uid":[pkg…]}}`; у Restr поле `kind`: bg | disable | nonet.
- `{"cmd":"modes_set","modes":{…}}` — всё целиком; `{"cmd":"app_group","uid","group","on":bool}`;
  `{"cmd":"app_rule","uid","profile","level":"none|watch|bg|hard|"}` (пусто — как у групп). Ответ — как у `modes`.
  После изменения ядро пересматривает профили сразу.
- В журнале действий поле `by`: пусто — вручную, `mode` — профили, `watch` — «много ест»; действия `disable`/`enable`
  и `nonet`/`net` рядом с `restrict`/`unrestrict`. `revert_all` возвращает всё: фон, отключённые пакеты, сеть.

### Сеть по приложениям (0.8)

- Ядро снимает `dumpsys netstats` (раздел BPF `mAppUidStatsMap`: байты и пакеты по uid с загрузки) раз в 5 мин и на
  каждой смене экрана/зарядки; разность — в корзине: `"net":[{"u":uid,"rp","rb","tp","tb"}]`. Так разность всегда
  относится к одному состоянию.
- `report.net_wakers` = `{"idle_ms","since","wifi_wakeups","mobile_wakeups","rx_packets","apps":[{"uid","label","packages",
  "kind","rx_packets","rx_bytes","tx_packets","tx_bytes","rx_per_hour","share","vpn"?}]}` — только покой (экран выкл, без
  зарядки). Пробуждения — наибольший из сетевых источников пробуждения в корзине (`qcom_rx_wakelock` и т. п. для Wi-Fi,
  `IPA_WS`/`rmnet_*` для мобильной сети). VPN-клиенты (пакеты с `android.net.VpnService`) в долях не участвуют.
  У приложения — `apps[].net_idle` с теми же полями.
- `apps[].parts` (только uid 1000) = `[{"key","title","explain","mah","mah_screen_off","share","top":[[имя,мА·ч]]}]`;
  `key`: screen | suspend | server_binder | server_own | systemui | sensors | security | vendor | other | noncpu.
- `system_work.server_mah`, `server_cpu_ms` — весь system_server за окно отчёта по записям ядра.

### Обновления (0.7)

В сеть ходит только приложение (`Updater.kt`): `GET https://api.github.com/repos/niazlv/zhor/releases/latest`, скачивание
`zhor-X.Y.Z.apk` и `SHA256SUMS` того же выпуска. Ядро в сеть не ходит.

- `config.update_check` (по умолчанию `true`) — раз в сутки ядро будит приложение рассылкой
  `cmd activity broadcast … -a dev.niazlv.zhor.CHECK_UPDATE -n dev.niazlv.zhor/.AlertReceiver` (время последней — файл
  `update_ping`; первая — через сутки после запуска ядра, при открытии приложение проверяет само). Нашлась версия новее
  установленной — уведомление в канале «Обновления», раз на версию.
- `{"cmd":"install_apk","path":"/data/user/0/dev.niazlv.zhor/cache/update/zhor-X.Y.Z.apk"}` → `{"ok","out"}` — только файл
  из папки приложения; ядро копирует его в `/data/local/tmp/zhor-update.apk` (файлы приложения system_server не читает),
  делает `pm install -r`, удаляет копию и при успехе открывает приложение снова (`cmd activity start-activity`). Новая
  версия сама ставит своё ядро, если его сборка новее. Ответа приложение может не получить — установка его закрывает;
  итог в `zhord.log`.
- Перед просьбой поставить приложение проверяет: SHA-256 из `SHA256SUMS`, имя пакета, `versionName` = версии выпуска
  и сертификат подписи — тот же, что у установленного (Android и сам не поставит поверх APK с другим ключом).

### Память под локальную модель (0.9)

`mem` — состояние; `set` — изменить настройки (`mem.json`), `poke: true` — сразу поискать процесс модели,
`exits: true` — ещё вылеты из `dumpsys activity exit-info` с `since` (мс, по умолчанию сутки; ядро кэширует 30 с).
```text
{"cfg": {"on":true,"llm_procs":["llama-server"],"protect":["com.android.systemui","com.miui.home"],"wsf":0,
         "keep_free_mb":0,"keep_to_mb":480,"low_mb":900,"crit_mb":450,"heavy_mb":700,"pause":true,
         "llm_ctl":"","kill":true,"need_mb":5000},
 "now": {"t","total_mb","free_mb","avail_mb","swap_total_mb","swap_used_mb","zram_mb","zram_orig_mb","psi_some","psi_full","wsf"},
 "llm": {"pid","name","dmabuf_mb","rss_mb","swap_mb","started"} | null,     // dmabuf_mb — закреплённая память модели
 "session": {"t0","t1","llm","wsf_from","wsf","wsf_fixes","min_avail_mb","max_psi","keeps","keep_mb","keep_ms",
             "min_free_mb","passes","pageout":[{"uid","name","mb","n"}],"killed":[{"t","uid","pid","name","adj","mb"}],
             "prep":{"before","after","target_mb","zram_mb","ms"}?,"exits","exits_protected","end"} | null,
 "paused": {"t","pkg","uid","app_mb","avail_mb","sent"} | null,             // Жор попросил выгрузить модель
 "last_free": <ответ mem_free> | null, "sessions": [session…],                // последние 10, новые первыми
 "protect": ["…"],                                                            // системные + «Важное» + из настроек
 "exits": [{"t","pkg","proc","user","uid","pid","imp","reason","desc","rss_mb","by":"umms|lmkd|zhor","protected"}],
 "exits_total", "exits_since"}
```
`protected` в вылетах — только список `protect` из настроек. `wsf` > 0 — держать `watermark_scale_factor`, пока
модель загружена; `keep_free_mb` > 0 — держать MemFree через `/sys/kernel/mi_reclaim/event` (оба по умолчанию
выключены: на HyperOS вредят).

`mem_free` — освободить память: `until_mb` (довести MemAvailable до) или `mb` (освободить ещё), без них — до
`need_mb`; `kill: false` — только zram. Ответ: `before`/`after` (как `now`), `target_mb`, `reached`, `zram_mb`,
`pageout`, `killed`, `ms`, `protected`.

Канал посредника: если `llm_ctl` задан, ядро пишет туда `pause zhor` / `resume zhor` (без блокировки: нет
читателя — нет записи). Посредник сам гасит и поднимает модель.

### `storage` (0.3) — считать только по открытию экрана настроек, не опрашивать
```json
{"dir":"/data/adb/zhor","total_bytes":8372358,
 "groups":[{"kind":"buckets","files":2,"bytes":2156184,"records":62,"from":ms,"to":ms},
           {"kind":"snaps","files":1,"bytes":..,"records":13,...},{"kind":"events",...},
           {"kind":"log","files":1,"bytes":1908,"records":null,"from":null,"to":null},
           {"kind":"history","files":3,"bytes":1789081,"records":97945,"from":ms,"to":ms}],   // (0.4) records — событий в памяти
 "days":[{"date":"2026-11-23","bytes":..,"records":..}],
 "mem_buckets":64,"mem_snaps":14,"config":{...}}
```
`buckets` — корзины ~1 мин (процессы/потоки/ток), `snaps` — снимки batterystats, `events` — экран/зарядка,
`history` **(0.4)** — история событий Android (`hist/ГГГГ-ММ-ДД.jsonl.gz`, ~0.7 МБ в сутки),
`alerts` и `actions` **(0.6)** — тревоги сторожа и действия с приложениями.
Даты файлов — местные.

### `export` (0.3)
`{"cmd":"export","kind":"report_json|report_text|raw","range":"24h"|"from":..,"to":..,"path":"<куда>"}`
→ `{"ok":true,"path":..,"kind":..,"bytes":..,"records":{...},"from":ms,"to":ms}`;
`records` для `raw` — `{"buckets","snaps","events","hist"}`, для отчётов — `{"apps","timeline","events"}`.
Разрешённые пути: `/data/user|data|user_de/.../dev.niazlv.zhor/...`, `/data/local/tmp/`, `/sdcard/`, `/storage/emulated/`;
иначе `{"error":"путь не разрешён: ..."}`. Проверено: файл в `/data/user/0/dev.niazlv.zhor/cache/`
получает владельца `u0_a562` и метку `app_data_file:s0:c50,...` — приложение читает его обычным `File`.
Примерные размеры: `raw` за 24 ч ~1.2 МБ (gzip), `report_json` ~0.5 МБ, `report_text` ~16 КБ.
Ядро пишет файл от root и отдаёт его владельцу и SELinux-метке родительской папки, поэтому путь —
в папке приложения (`context.cacheDir`). Дальше приложение копирует файл, куда выберет пользователь
(SAF `ACTION_CREATE_DOCUMENT`) или отдаёт через «Поделиться». `raw` — все записи за интервал в
`.jsonl.gz` (строки `{"type":"bucket"|"snap"|"event"|"hist",...}`; `hist` **(0.4)** —
`{"t0","t1","kind","uid","name","open"}`).

### `prune` (0.3) — только после подтверждения пользователя
`{"cmd":"prune","before":ms}` или `{"cmd":"prune","all":true}` → `{"ok":true,"removed_files":n,"freed_bytes":..}`.
Удаляет корзины, снимки и события (до `before` или все) и с диска, и из памяти; после очистки ядро
само снимет новый снимок batterystats. Необратимо. **(0.4)** История событий тоже: всё до `before` (или всё),
и ядро запоминает границу (`hist/.floor`), чтобы не вернуть удалённое из буфера Android при следующем снимке. **(0.6)** Тревоги сторожа — тоже; журнал действий (`actions.jsonl`) — нет: по нему Жор возвращает ограничения фона.

@file:OptIn(ExperimentalMaterial3Api::class)

package dev.niazlv.zhor

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.History
import androidx.compose.material.icons.outlined.Memory
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material.icons.outlined.Shield
import androidx.compose.material.icons.outlined.WarningAmber
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.delay
import org.json.JSONArray
import org.json.JSONObject

// ───────────────────────────── данные (ядро 0.9: команда mem) ─────────────────────────────

data class MemNow(
    val totalMb: Long, val freeMb: Long, val availMb: Long, val swapUsedMb: Long, val swapTotalMb: Long,
    val zramMb: Long, val zramOrigMb: Long, val psiSome: Double, val psiFull: Double, val wsf: Int,
) {
    companion object {
        fun parse(o: JSONObject?) = MemNow(
            o?.optLong("total_mb") ?: 0, o?.optLong("free_mb") ?: 0, o?.optLong("avail_mb") ?: 0,
            o?.optLong("swap_used_mb") ?: 0, o?.optLong("swap_total_mb") ?: 0, o?.optLong("zram_mb") ?: 0,
            o?.optLong("zram_orig_mb") ?: 0, o?.optDouble("psi_some", 0.0) ?: 0.0, o?.optDouble("psi_full", 0.0) ?: 0.0,
            o?.optInt("wsf") ?: 0,
        )
    }
}

data class MemLlm(val pid: Int, val name: String, val dmabufMb: Double, val rssMb: Double, val swapMb: Double, val started: Long) {
    companion object {
        fun parse(o: JSONObject?) = o?.let {
            MemLlm(it.optInt("pid"), it.optString("name"), it.optDouble("dmabuf_mb", 0.0), it.optDouble("rss_mb", 0.0), it.optDouble("swap_mb", 0.0), it.optLong("started"))
        }
    }
}

data class MemFreed(val uid: Int, val name: String, val mb: Double, val n: Int)
data class MemKilled(val t: Long, val uid: Int, val name: String, val adj: Int, val mb: Double)

data class MemSession(
    val t0: Long, val t1: Long, val llm: MemLlm?, val wsfFrom: Int, val wsf: Int, val wsfFixes: Int,
    val minAvailMb: Long, val maxPsi: Double, val passes: Int, val pageout: List<MemFreed>, val killed: List<MemKilled>,
    val prepBefore: Long?, val prepAfter: Long?, val exits: Int, val exitsProtected: Int, val end: String,
    val keeps: Int, val keepMb: Long, val minFreeMb: Long,
) {
    val pageoutMb get() = pageout.sumOf { it.mb }

    companion object {
        fun parse(o: JSONObject?): MemSession? {
            o ?: return null
            val prep = o.optJSONObject("prep")
            return MemSession(
                o.optLong("t0"), o.optLong("t1"), MemLlm.parse(o.optJSONObject("llm")), o.optInt("wsf_from"), o.optInt("wsf"), o.optInt("wsf_fixes"),
                o.optLong("min_avail_mb"), o.optDouble("max_psi", 0.0), o.optInt("passes"), freed(o.optJSONArray("pageout")), killed(o.optJSONArray("killed")),
                prep?.optLong("before")?.takeIf { prep.has("before") }, prep?.optLong("after")?.takeIf { prep.has("after") },
                o.optInt("exits"), o.optInt("exits_protected"), o.optString("end"),
                o.optInt("keeps"), o.optLong("keep_mb"), o.optLong("min_free_mb"),
            )
        }

        fun freed(a: JSONArray?) = (0 until (a?.length() ?: 0)).map { a!!.getJSONObject(it) }
            .map { MemFreed(it.optInt("uid"), it.optString("name"), it.optDouble("mb", 0.0), it.optInt("n", 1)) }

        fun killed(a: JSONArray?) = (0 until (a?.length() ?: 0)).map { a!!.getJSONObject(it) }
            .map { MemKilled(it.optLong("t"), it.optInt("uid"), it.optString("name"), it.optInt("adj"), it.optDouble("mb", 0.0)) }
    }
}

data class MemPaused(val t: Long, val pkg: String, val uid: Int, val appMb: Double, val availMb: Long, val sent: Boolean)

data class MemExit(
    val t: Long, val pkg: String, val proc: String, val user: Int, val uid: Int, val imp: Int,
    val reason: String, val desc: String, val rssMb: Double, val by: String, val protected: Boolean,
)

data class MemInfo(
    val now: MemNow, val llm: MemLlm?, val session: MemSession?, val paused: MemPaused?, val sessions: List<MemSession>,
    val protect: List<String>, val cfgProtect: List<String>, val on: Boolean, val pause: Boolean, val wsf: Int, val ctl: String,
    val exits: List<MemExit>?, val exitsSince: Long, val exitsTotal: Int,
) {
    companion object {
        fun parse(o: JSONObject): MemInfo {
            val cfg = o.optJSONObject("cfg")
            val strs = { a: JSONArray? -> (0 until (a?.length() ?: 0)).map { a!!.optString(it) } }
            val p = o.optJSONObject("paused")
            val ex = o.optJSONArray("exits")
            return MemInfo(
                MemNow.parse(o.optJSONObject("now")), MemLlm.parse(o.optJSONObject("llm")), MemSession.parse(o.optJSONObject("session")),
                p?.let { MemPaused(it.optLong("t"), it.optString("pkg"), it.optInt("uid"), it.optDouble("app_mb", 0.0), it.optLong("avail_mb"), it.optBoolean("sent")) },
                o.optJSONArray("sessions")?.let { a -> (0 until a.length()).mapNotNull { MemSession.parse(a.optJSONObject(it)) } }.orEmpty(),
                strs(o.optJSONArray("protect")), strs(cfg?.optJSONArray("protect")),
                cfg?.optBoolean("on", true) ?: true, cfg?.optBoolean("pause", true) ?: true, cfg?.optInt("wsf") ?: 0, cfg?.optString("llm_ctl").orEmpty(),
                ex?.let { a ->
                    (0 until a.length()).map { a.getJSONObject(it) }.map {
                        MemExit(
                            it.optLong("t"), it.optString("pkg"), it.optString("proc"), it.optInt("user"), it.optInt("uid"), it.optInt("imp"),
                            it.optString("reason"), it.optString("desc"), it.optDouble("rss_mb", 0.0), it.optString("by"), it.optBoolean("protected"),
                        )
                    }
                },
                o.optLong("exits_since"), o.optInt("exits_total", ex?.length() ?: 0),
            )
        }
    }
}

// ───────────────────────────── экран ─────────────────────────────

private fun gb(mb: Double) = if (mb >= 1024) "${Fmt.d1(mb / 1024)} ГБ" else "${Fmt.d0(mb)} МБ"
private fun gb(mb: Long) = gb(mb.toDouble())

/** Важность процесса в момент смерти (ActivityManager.RunningAppProcessInfo.importance). */
private fun impName(i: Int) = when {
    i <= 100 -> "был на экране"
    i <= 125 -> "служба переднего плана"
    i <= 200 -> "было видно"
    i <= 230 -> "заметная работа"
    i <= 325 -> "служба"
    i <= 400 -> "в кэше"
    else -> "фон"
}

private fun whoKilled(e: MemExit) = when {
    e.by == "zhor" -> "Жор: место под модель"
    e.desc.contains("umms_pressure") -> "HyperOS: давление памяти"
    e.desc.contains("umms_launch") -> "HyperOS: место под запуск"
    e.desc.contains("umms") -> "HyperOS: самопроверка памяти"
    else -> "Android (lmkd): нехватка памяти"
}

@Composable
fun MemoryScreen(vm: Vm, navi: Navi) {
    // пока экран открыт — раз в 5 с (вылеты ядро кэширует на 30 с)
    LaunchedEffect(Unit) {
        while (true) {
            vm.loadMem()
            delay(5_000)
        }
    }
    val m = vm.mem.value()
    Scaffold(
        topBar = {
            DetailTopBar("Память и модель", "локальная LLM, давление памяти, вылеты", onBack = { navi.back() }) {
                IconButton(onClick = { vm.loadMem() }) { Icon(Icons.Outlined.Refresh, "обновить") }
            }
        },
    ) { pad ->
        LazyColumn(Modifier.padding(pad).fillMaxSize(), contentPadding = PaddingValues(bottom = 32.dp)) {
            when (val r = vm.mem) {
                is Res.Err -> item(key = "err") {
                    ErrorCard(if (r.unsupported) "Нужно ядро 0.9" else "Ядро не ответило", r.msg) { vm.loadMem() }
                }
                else -> if (m == null) item(key = "sk") { SkeletonCard(4) } else {
                    item(key = "model") { ModelCard(vm, m) }
                    m.session?.let { s -> item(key = "session") { SessionCard(vm, s, live = true) } }
                    item(key = "exits") { ExitsCard(vm, m) }
                    if (m.sessions.isNotEmpty()) item(key = "past") { PastCard(vm, m.sessions) }
                    item(key = "prot") { ProtectCard(vm, m) }
                }
            }
        }
    }
}

@Composable
private fun ModelCard(vm: Vm, m: MemInfo) {
    val n = m.now
    Section("Модель", sub = m.llm?.let { "${it.name}, pid ${it.pid}" } ?: "не загружена", icon = Icons.Outlined.Memory) {
        m.paused?.let { p ->
            LevelPill(Lvl.WARN, "На паузе: на экране ${vm.labelOfPackage(p.pkg)} (${gb(p.appMb)}) — модель вернётся, когда оно уйдёт")
            Spacer(Modifier.height(8.dp))
        }
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            val llmMb = m.llm?.dmabufMb ?: 0.0
            MetricTile("Модель", if (llmMb > 0) Fmt.d1(llmMb / 1024) else "—", Modifier.weight(1f), unit = if (llmMb > 0) "ГБ" else null, sub = "закреплённая")
            val availLvl = when {
                n.availMb < 500 -> Lvl.BAD
                n.availMb < 1000 -> Lvl.WARN
                else -> Lvl.GOOD
            }
            MetricTile("Доступно", Fmt.d1(n.availMb / 1024.0), Modifier.weight(1f), unit = "ГБ", sub = "свободно ${n.freeMb} МБ", lvl = availLvl)
            val psiLvl = when {
                n.psiSome >= 20 -> Lvl.BAD
                n.psiSome >= 5 -> Lvl.WARN
                else -> Lvl.GOOD
            }
            MetricTile("Давление", Fmt.d0(n.psiSome), Modifier.weight(1f), unit = "%", sub = "ждут память (PSI)", lvl = psiLvl)
        }
        Spacer(Modifier.height(10.dp))
        // куда ушла память: модель, zram, остальное занятое, доступное
        val total = n.totalMb.coerceAtLeast(1).toDouble()
        val llm = m.llm?.dmabufMb ?: 0.0
        val zram = n.zramMb.toDouble()
        val avail = n.availMb.toDouble()
        val other = (total - llm - zram - avail).coerceAtLeast(0.0)
        StackBar(listOf(Pal.cpu to llm, Pal.radio to zram, Pal.other to other, Pal.plug to avail))
        Spacer(Modifier.height(6.dp))
        Legend(listOf(Pal.cpu to "модель ${gb(llm)}", Pal.radio to "zram ${gb(zram)}", Pal.other to "система и приложения ${gb(other)}", Pal.plug to "доступно ${gb(avail)}"))
        Spacer(Modifier.height(6.dp))
        KV("Своп (zram)", "${gb(n.swapUsedMb)} из ${gb(n.swapTotalMb)}", sub = "сжато в ${gb(n.zramMb)} памяти")
        KV("Совсем свободно (MemFree)", "${n.freeMb} МБ", lvl = if (n.freeMb < 246) Lvl.WARN else Lvl.NONE, sub = "HyperOS начинает убивать ниже ~246 МБ")
        Explain(
            "Модель на NPU держит закреплённую память, которую нельзя вытолкнуть в своп. Остальному телефону остаётся мало, и HyperOS " +
                "начинает выбивать приложения: пока совсем свободной памяти меньше ~0,24 ГБ, он убивает, а при высоком давлении — даже то, что на экране. " +
                "Жор перед загрузкой выталкивает фон в zram (приложения остаются живы, чужой кэш не убивает — иначе первыми жертвами станут защищённые), " +
                "пока модель загружена — дожимает фон, а если открыть тяжёлое приложение и памяти почти не останется, выгружает модель до его ухода с экрана.",
        )
    }
}

@Composable
private fun SessionCard(vm: Vm, s: MemSession, live: Boolean) {
    Section(if (live) "Пока модель загружена" else "Сеанс", sub = "с ${Fmt.human(s.t0)}", icon = Icons.Outlined.Shield) {
        if (s.prepBefore != null && s.prepAfter != null) KV("Подготовка перед загрузкой", "${gb(s.prepBefore)} → ${gb(s.prepAfter)}", sub = "доступно до и после")
        KV("Вытолкнуто в zram", gb(s.pageoutMb), sub = "${s.pageout.size} ${Fmt.plural(s.pageout.size.toLong(), "процесс", "процесса", "процессов")}, дожимов при давлении: ${s.passes}")
        if (s.killed.isNotEmpty()) KV("Убито Жором", "${s.killed.size}", sub = "только кэш и фон, не защищённые", lvl = Lvl.INFO)
        if (s.keeps > 0) KV("Держал свободной ≥ 0,3 ГБ", "${s.keeps} ${Fmt.plural(s.keeps.toLong(), "раз", "раза", "раз")}", sub = "попросил у ядра ${gb(s.keepMb)}; меньше всего было ${s.minFreeMb} МБ")
        KV("Меньше всего доступно", gb(s.minAvailMb), lvl = if (s.minAvailMb < 500) Lvl.WARN else Lvl.NONE)
        KV("Давление памяти до", "${Fmt.d0(s.maxPsi)} %")
        if (s.wsf > 0) KV("Водяной знак", "${s.wsfFrom} → ${s.wsf}", sub = "HyperOS сбивал его ${s.wsfFixes} раз — Жор возвращал")
        if (s.pageout.isNotEmpty()) {
            Spacer(Modifier.height(6.dp))
            Text("Кто отдал память", style = MaterialTheme.typography.labelLarge)
            MoreList(s.pageout.sortedByDescending { it.mb }, initial = 6, key = "po") { f ->
                ProcRow(vm, f.uid, f.name, gb(f.mb), if (f.n > 1) "${f.n} раза" else null)
            }
        }
        if (s.killed.isNotEmpty()) {
            Spacer(Modifier.height(6.dp))
            Text("Убитые при подготовке", style = MaterialTheme.typography.labelLarge)
            MoreList(s.killed.sortedByDescending { it.mb }, initial = 5, key = "kl") { k ->
                ProcRow(vm, k.uid, k.name, gb(k.mb), "adj ${k.adj}")
            }
        }
    }
}

@Composable
private fun ProcRow(vm: Vm, uid: Int, name: String, value: String, sub: String?) {
    val pkg = name.substringBefore(':')
    val suffix = name.substringAfter(':', "").let { if (it.isEmpty()) "" else ":$it" }
    val user = if (uid >= 100_000) " (польз. ${uid / 100_000})" else ""
    Row(Modifier.fillMaxWidth().padding(vertical = 3.dp), verticalAlignment = Alignment.CenterVertically) {
        UidIcon(vm, uid, pkg, 26.dp)
        Spacer(Modifier.width(10.dp))
        Column(Modifier.weight(1f)) {
            Text(vm.labelOfPackage(pkg) + suffix + user, style = MaterialTheme.typography.bodyMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
            if (sub != null) Text(sub, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        Text(value, style = MaterialTheme.typography.bodyMedium.merge(NumStyle))
    }
}

@Composable
private fun ExitsCard(vm: Vm, m: MemInfo) {
    val ex = m.exits
    Section("Вылеты из-за памяти", sub = "за сутки: кого выбили HyperOS, Android и Жор", icon = Icons.Outlined.WarningAmber, iconTint = Lvl.WARN.color()) {
        if (ex == null) {
            SkeletonLine(0.6f, 14.dp, shimmerBrush())
            return@Section
        }
        val prot = ex.count { it.protected }
        val umms = ex.count { it.by == "umms" }
        val lmk = ex.count { it.by == "lmkd" }
        val ours = ex.count { it.by == "zhor" }
        KV("Всего", "${maxOf(m.exitsTotal, ex.size)}", sub = "HyperOS $umms · lmkd $lmk · Жор $ours" + if (m.exitsTotal > ex.size) " (из последних ${ex.size})" else "")
        KV("Из защищённых", "$prot", lvl = if (prot > 0) Lvl.BAD else Lvl.GOOD)
        if (ex.isNotEmpty()) {
            Spacer(Modifier.height(6.dp))
            MoreList(ex, initial = 8, key = "ex") { e ->
                val pkg = e.pkg.ifEmpty { e.proc.substringBefore(':') }
                val suffix = e.proc.substringAfter(':', "").let { if (it.isEmpty()) "" else ":$it" }
                Row(Modifier.fillMaxWidth().padding(vertical = 3.dp), verticalAlignment = Alignment.CenterVertically) {
                    UidIcon(vm, e.uid, pkg, 26.dp)
                    Spacer(Modifier.width(10.dp))
                    Column(Modifier.weight(1f)) {
                        Row(verticalAlignment = Alignment.CenterVertically) {
                            Text(
                                vm.labelOfPackage(pkg) + suffix + if (e.user > 0) " (польз. ${e.user})" else "",
                                Modifier.weight(1f, fill = false), style = MaterialTheme.typography.bodyMedium,
                                fontWeight = if (e.protected) FontWeight.SemiBold else FontWeight.Normal, maxLines = 1, overflow = TextOverflow.Ellipsis,
                            )
                            if (e.protected) {
                                Spacer(Modifier.width(6.dp))
                                Pill("защищённое", Lvl.BAD.color())
                            }
                        }
                        Text("${whoKilled(e)} · ${impName(e.imp)}" + if (e.rssMb > 0) " · ${gb(e.rssMb)}" else "", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                    Text(Fmt.clock(e.t), style = MaterialTheme.typography.bodySmall.merge(NumStyle), color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
        }
        Explain(
            "Из журнала Android (dumpsys activity exit-info). «HyperOS» — UMMS, менеджер памяти Xiaomi (umms_pressure, umms_selfcheck); " +
                "«lmkd» — стандартный убийца Android при нехватке памяти; «Жор» — то, что Жор сам убрал перед загрузкой модели.",
        )
    }
}

@Composable
private fun PastCard(vm: Vm, list: List<MemSession>) {
    Section("Прошлые сеансы модели", icon = Icons.Outlined.History) {
        list.take(10).forEach { s ->
            val dur = if (s.t1 > 0) Fmt.dur(s.t1 - s.t0) else "идёт"
            KV(
                Fmt.span(s.t0, if (s.t1 > 0) s.t1 else System.currentTimeMillis()),
                if (s.exitsProtected > 0) "вылетов ${s.exits}, защищённых ${s.exitsProtected}" else "вылетов ${s.exits}",
                lvl = if (s.exitsProtected > 0) Lvl.BAD else Lvl.GOOD,
                sub = "$dur · модель ${gb(s.llm?.dmabufMb ?: 0.0)} · в zram ${gb(s.pageoutMb)} · меньше всего доступно ${gb(s.minAvailMb)}" +
                    if (s.end == "paused") " · выгружена ради тяжёлого приложения" else "",
            )
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ProtectCard(vm: Vm, m: MemInfo) {
    Section("Кого Жор не трогает", icon = Icons.Outlined.Shield) {
        FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            m.cfgProtect.forEach { Pill(vm.labelOfPackage(it), Pal.plug) }
            Pill("приложение на экране", Pal.plug)
            Pill("группа «Важное»", Pal.plug)
            Pill("демоны и сама модель", Pal.plug)
        }
        Explain("Ещё ${(m.protect.size - m.cfgProtect.size).coerceAtLeast(0)} системных пакетов и приложений из «Важного» (рабочий стол, клавиатура, звонки, SMS, службы Google…) и всё, что не приложение: демоны, chroot-окружения, сама модель. Чтобы Жор не трогал своё приложение, добавьте его в группу «Важное» (Профили и группы).")
        Spacer(Modifier.height(6.dp))
        SwitchRow("Следить за моделью", "держать водяной знак, дожимать фон в zram, пока модель загружена", m.on) { vm.memSet(JSONObject().put("on", it)) }
        if (m.ctl.isNotEmpty()) SwitchRow("Выгружать модель ради тяжёлого приложения", "если оно на экране, а памяти почти нет; вернётся сама", m.pause) { vm.memSet(JSONObject().put("pause", it)) }
        Explain("Команды в терминале: zhord mem — состояние, zhord mem exits — вылеты, zhord mem free — освободить память вручную.")
    }
}

@Composable
private fun SwitchRow(title: String, sub: String, on: Boolean, onChange: (Boolean) -> Unit) {
    Row(Modifier.fillMaxWidth().padding(vertical = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text(title, style = MaterialTheme.typography.bodyLarge)
            Text(sub, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        Spacer(Modifier.width(8.dp))
        Switch(checked = on, onCheckedChange = onChange)
    }
}

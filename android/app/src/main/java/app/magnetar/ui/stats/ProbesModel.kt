package app.magnetar.ui.stats

import app.magnetar.api.ProbeBackfillStats
import app.magnetar.api.ProbeCorrectionStats
import app.magnetar.api.WorkerStats
import app.magnetar.api.named
import app.magnetar.ui.common.formatAgo
import app.magnetar.ui.common.formatNumber
import app.magnetar.ui.detail.AUDIO_KIND_LABELS
import app.magnetar.ui.detail.SUB_KIND_LABELS
import java.util.Locale

/*
 * The "Header probes" section of the Status tab (D117, D118, docs/PROBES.md §10): the server's
 * backfill queue and each worker's backfill counters. Counts only.
 */

/**
 * Torrents in the probe queue. The server keeps only the best of the catalogue there (about
 * 200,000 at most), so this is no measure of what is left to probe, and no percentage is shown.
 * A `remaining` lower than its parts (counts taken a moment apart) uses the parts.
 */
fun backfillQueued(b: ProbeBackfillStats): Long =
    maxOf(b.remaining, b.waiting + b.leased + b.retrying).coerceAtLeast(0)

/** Label of a closed outcome (`no_peers` → "no peers"). */
fun outcomeLabel(outcome: String?): String = when (outcome) {
    // Closed with no recorded outcome: the server sends a blank name.
    null, "" -> "unknown"
    "no_peers" -> "no peers"
    "v2_only" -> "v2 only"
    "adult" -> "adult"
    "blocked" -> "blocked"
    "gone" -> "gone"
    "private" -> "private"
    "invalid" -> "invalid"
    "oversize" -> "too large"
    else -> outcome.trim().ifEmpty { "unknown" }.replace('_', ' ')
}

/** The backfill queue as label → value lines. */
fun backfillLines(b: ProbeBackfillStats, locale: Locale = Locale.getDefault(), nowSec: Long = System.currentTimeMillis() / 1000): List<Pair<String, String>> =
    buildList {
        add("Probed" to formatNumber(b.probed.coerceAtLeast(0), locale))
        add("In the queue" to formatNumber(backfillQueued(b), locale))
        add(
            "Waiting / leased / retrying" to
                "${formatNumber(b.waiting, locale)} / ${formatNumber(b.leased, locale)} / ${formatNumber(b.retrying, locale)}",
        )
        val closed = b.closed.named()
        if (closed.isNotEmpty()) {
            add("Closed" to formatNumber(closed.sumOf { it.count }, locale))
            for (c in closed) add("  " + outcomeLabel(c.name) to formatNumber(c.count, locale))
        }
        add(
            "Queue fill" to when {
                b.filling -> "filling now"
                b.filledAt != null -> "last pass " + formatAgo(b.filledAt, nowSec)
                else -> "not filled yet"
            },
        )
        if (b.at > 0) add("Counted" to formatAgo(b.at, nowSec))
    }

/** Badges of a worker card: what it is set to do. */
fun workerBadges(w: WorkerStats): List<String> = buildList {
    val d = w.dht ?: return@buildList
    // Older workers send no `discover` and always discover.
    if (d.discover == false) add("discovery off")
    if (d.backfill != null) add("backfill on")
    if (d.probe != null) add("probes on")
}

/**
 * A worker's backfill counters: the server's totals since it started, then what the worker's
 * last heartbeat said (since the worker started). Empty when it never took part.
 */
fun workerBackfillLines(w: WorkerStats, locale: Locale = Locale.getDefault()): List<Pair<String, String>> = buildList {
    val b = w.dht?.backfill
    if (w.backfillLeasedTotal == 0L && w.backfillProbedTotal == 0L && w.backfillUnprobedTotal == 0L && b == null) return@buildList
    add("Leased" to formatNumber(w.backfillLeasedTotal, locale))
    add(
        "Probed / without a probe" to
            "${formatNumber(w.backfillProbedTotal, locale)} / ${formatNumber(w.backfillUnprobedTotal, locale)}",
    )
    if (b != null) {
        add("In the worker now" to formatNumber(b.outstanding, locale))
        add("Fetched / no peers / failed" to "${formatNumber(b.fetched, locale)} / ${formatNumber(b.noPeers, locale)} / ${formatNumber(b.failed, locale)}")
        if (b.leaseErrors > 0) add("Lease errors" to formatNumber(b.leaseErrors, locale))
    }
}

/** The user corrected or checked at least one track (D131): worth a "Your corrections" block. */
fun hasCorrections(s: ProbeCorrectionStats?): Boolean = s != null && s.tracks + s.added > 0

/** "SDH (subtitles)", "Audio description (audio)". */
private fun kindTitle(track: String, kind: String): String {
    val labels = if (track == "audio") AUDIO_KIND_LABELS else SUB_KIND_LABELS
    val label = (labels[kind] ?: kind.replace('_', ' ')).replaceFirstChar { it.uppercaseChar() }
    return "$label (" + (if (track == "audio") "audio" else "subtitles") + ")"
}

/**
 * "Your corrections" (D130, D131): what the user checked against VLC, and how often each
 * detector source was wrong ("SDH (subtitles) from track names" → "4 of 31 wrong"). At most
 * 8 kind lines (the server sends the most wrong first) and 4 missed kinds.
 */
fun correctionLines(s: ProbeCorrectionStats, locale: Locale = Locale.getDefault()): List<Pair<String, String>> = buildList {
    fun n(v: Long) = formatNumber(v, locale)
    add("Tracks checked" to n(s.tracks))
    add("Matched VLC" to n(s.checked))
    add("Corrected" to n(s.corrected))
    add("Not in the file" to n(s.removed))
    add("Added by you" to n(s.added))
    val l = s.languages
    add("Languages" to "${n(l.wrong)} of ${n(l.checked)} wrong" + if (l.filled > 0) ", ${n(l.filled)} filled in" else "")
    for (k in s.kinds.take(8)) {
        val from = if (k.source == "name") "track names" else "file flags"
        add("${kindTitle(k.track, k.kind)} from $from" to "${n(k.wrong)} of ${n(k.checked)} wrong")
    }
    for (m in s.missed.take(4)) add("${kindTitle(m.track, m.kind)} missed" to n(m.count))
}

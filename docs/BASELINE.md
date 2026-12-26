# Measurements

What was measured on the crawl limits and on the database of version 0.4.0, and what the older version did
where it was measured too. Older results are in docs/benchmarks/, docs/DHT.md §13 to §20 and docs/SEARCH.md.

**How to read this page.** Most database figures come from generated data on one laptop, on a Postgres 18.6
with `fsync=off` (it does not wait for the disk), often while other work ran on the machine. They compare two
ways of doing the same thing. They do not say how fast your server will be. On a real index, and on a disk
that has to be waited for, every one of them is **UNVERIFIED**, except the copy of a real
index at the end of this page.

## The crawl on a line

`polite` mode, one DHT node, no UPnP, no header probes, no seed checks, an empty database. A second program made
one test connection a second to the router and one to the internet, asked one DNS question, and stopped the
crawl at the first fault. It also watched for a minute before and five minutes after most runs.

"Addresses" is the largest number of different addresses the worker held within 300 s. "Entries" is the
worker's own estimate of what the router has to remember. **No router's own counters could be read**, so "clean"
means: as seen from the machine on the line. Neither router is the one that failed in October 2026 (D109).

### A home line

| | Very low | Low | **`home`** | Double | `shared` |
|---|---:|---:|---:|---:|---:|
| Length | 10 min | 15 min | **30 min** | 15 min | 2 h |
| Limit: addresses per 300 s | 256 | 512 | **1,024** | 2,048 | 4,096 |
| Limit: DHT queries/s | 2 | 5 | **10** | 20 | 40 |
| Limit: new TCP connections/s | 1 | 2 | **3** | 6 | 12 |
| Addresses, at most | 166 | 439 | **890** | 1,913 | 3,936 |
| Entries, at most | 238 | 356 | **451** | 719 | 1,370 |
| DHT queries sent | 299 | 1,481 | **5,585** | 5,604 | 102,648 |
| TCP connections tried / made | 266 / 84 | 1,109 / 325 | **4,458 / 1,236** | 4,657 / 1,293 | 83,445 / 22,649 |
| Torrents stored | 27 | 55 | **374** | 353 | 6,881 (about 3,470 an hour) |
| Internet latency before / during (median) | 5.2 / 5.3 ms | 5.3 / 5.3 ms | **5.2 / 5.2 ms** | 5.3 / 5.3 ms | 5.3 / 5.3 ms |
| Test connections lost | 0 | 0 | **1 of 1,799** | 0 of 900 | 0 of 7,193 |

One DNS answer was lost in the `home` run too. The addresses and entries were read once a minute.

In the 2-hour run with `shared` the latency did not drift (5.3 to 5.4 ms from one quarter hour to the next), and was 6.7 ms at the
99th percentile. One test connection took 1,007 ms, which is what a lost packet and its retry look like. The machine's own table held
at most 3,963 entries, under the ceiling of 5,000, so the crawl was never paused. It came close to its 4,096 addresses, and
that limit, not the 40 queries/s, set the pace: 14 queries/s on average. The worker used at most 169 MB of memory.

### A second line, with a server

The line and the machine are shared with a server's other services, a torrent client among them. These held about
5,800 to 6,000 connection entries on the machine before the last three runs.

| | `home` limits | Double | `shared`, first run | **`shared`** |
|---|---:|---:|---:|---:|
| Length | 15 min | 15 min | 15 min | **2 h** |
| Limit: addresses per 300 s | 1,024 | 2,048 | 4,096 | **4,096** |
| Limit: DHT queries/s | 10 | 20 | 40 | **40** |
| Limit: new TCP connections/s | 3 | 6 | 12 | **12** |
| Limit: TCP sockets / fetches at once | 50 / 8 | 100 / 16 | 200 / 32 | **200 / 32** |
| Addresses, at most | 885 | 1,839 | 3,220 | **about 3,200** |
| Entries, at most | 431 | 697 | 1,497 | not noted |
| DHT queries sent | 2,415 | 6,230 | 10,902 | **82,407** |
| TCP connections tried / made | 2,149 / 570 | 4,594 / 1,206 | 7,396 / 1,941 | **63,391 / 17,701** |
| Torrents stored | 156 | 368 | 669 | **5,483** (2,740 an hour) |
| Paused by the entry ceiling | not noted | 11 times, 75 s | 12 times, 225 s | **115 times, 1,995 s (28 %)** |
| Test connections lost | 0 | 0 | 0 | **0 of 7,194** |

In the 2-hour run the internet latency was 5.2 ms (median), as before the crawl, 5.8 ms at the 99th percentile and 9
ms at most, with no drift from one quarter hour to the next (5.16 to 5.23 ms). The router answered in 0.8 ms
(median) and 3.2 ms (99th percentile). The worker used at most 83 MB of memory.

**The pauses.** For these tests the ceiling on the machine's own connection table
(`MAGNETAR_CONNTRACK_CEILING`) was set to 7,000. The other services filled most of that, so this ceiling set the pace, not the
line: the crawl sent 11.4 queries/s on average where 40 were allowed.

**One run was stopped.** An earlier 2-hour run ended after 12 minutes: a large download on the same machine filled
the 1 Gbit/s port, latency rose from 5 to 41 ms, and the guard stopped the crawl. The latency fell when the
download did. So a slow line stops the crawl whatever made it slow.

### Finding peers: from the source or by lookup

`MAGNETAR_DHT_COLLECT=source` (the default, D160) asks the node that named a hash for its peers. `lookup` is the
older method, which walks the DHT for each hash. On the home line, 30 minutes, `home` limits:

| | `source` | `lookup` |
|---|---:|---:|
| Torrents stored | 374 | 12 |
| Addresses, at most | 890 | 355 |
| DHT queries sent | 5,585 | 1,936 |
| TCP connections tried | 4,458 | 308 |

This is not a clean comparison. The `lookup` run was paused for about 5 of its 30 minutes, and the limits allow
lookups only 15 % of the addresses. It shows what the older method gives under the new limits, not what the older version gave.

On the machine's own loopback, against simulated nodes and peers:

| | Before | Now |
|---|---|---|
| Addresses contacted to find peers for 192 hashes (D160) | 315 | 19 |
| Connection attempts a minute at 5/s, minutes 1 to 5 (D159) | 151, 0, 0, 0, 0 | 300 each |
| The same at 40/s | 2,065, then about 1,616 | 2,400 each |

In the first row every source has a peer that answers, which is not so in the real DHT. The second row uses peers that
never answer.

### Not covered

Header probes and seed checks during the crawl; `aggressive` mode and `direct`; the main server on the same
line; a busy evening; runs of more than 2 hours, or more than 30 minutes with `home`; other routers.

## The database

### Storing what workers send (D172)

Batches of 500 results with 9 new torrents each, 35 files per torrent on average. "Now" had 1 million
`dht_seen` rows and 200,000 torrents in its tables. The older version was measured with **empty** tables, which favours it.

| | Results/s | WAL per torrent | A batch, median | A batch, slowest |
|---|---:|---:|---:|---:|
| Older version, 1 upload at a time | 1,329 | 9,441 bytes | 336 ms | 1,065 ms |
| Now, 1 at a time | 5,422 | 4,252 bytes | 81 ms | 119 ms |
| Now, 4 at a time | 15,114 | 4,263 bytes | 116 ms | 179 ms |

The rows are written many times faster than any worker can fetch torrents, so this is about load on the server and
its disk, not about the crawl rate.

### Storing Nostr events (D168)

One page of 500 signed torrent events with 10 files each:

| | Time | Commits | WAL |
|---|---:|---:|---:|
| Older version, new events | 1,525 ms | 996 | 5.1 MB |
| Now, new events | 244 to 262 ms | 2 | 2.9 MB |
| Older version, the same events again | 450 ms | 507 | 0 |
| Now, the same events again | 2 ms | 0 | 0 |

### Relay filters (D169)

600,000 events, warm cache, 500 answers at most unless noted:

| Filter | Before | Now |
|---|---:|---:|
| 1 rare tag | under 1 ms | under 1 ms |
| 1 rare tag, 1 answer, nearly all tags unique | 850 ms | under 1 ms |
| 100 rare tags | 2 to 4 ms | 2 ms |
| 1,000 rare tags | 16 s | 12 to 18 ms |
| 1 tag that 30 % of the events have | 1 to 2 ms | 45 to 50 ms |
| By kind (700,000 events) | 3.2 s the first time, then 0.2 s | 13 to 36 ms |

A common tag costs about 40 ms more than before. The slowest case left is a tag that more than 10,000 events have, of
which none fits the rest of the filter: 1 to 3 s.

### Trust scores (D171)

A publisher with 300,000 listings:

| | Time |
|---|---:|
| Collecting the publisher's numbers | 230 to 290 ms |
| New score equals the old one | 1 ms |
| Walk that changes nothing | 0.4 s |
| New score for all listings | 13 s, in 60 transactions of about 220 ms |

### Seed checks (D175, D180)

A table of 1 million torrents, batches of 1,000:

| | Time |
|---|---:|
| Handing out a batch | median 32 ms, at most 54 ms |
| Storing its results | median 38 ms, at most 62 ms |
| Counting the checks handed out, for the status page (2 million torrents) | 133 to 153 ms, at most every 30 s |

Without `plan_for_arrays` (docs/SCHEMA.md, rule 21c), the same statements get slow from the sixth batch on, because Postgres
then keeps a plan made for ten rows. 200,000 torrents, unoptimised build:

| | First batches | From the sixth, before | Now |
|---|---:|---:|---:|
| 1,000 results | 50 ms | 270 to 370 ms | as the first |
| 5,000 results | 0.3 s | 4.8 to 5.9 s | as the first |
| A page with 4 mute lists of 5,000 accounts | 1.1 s | 47 to 49 s | as the first |

### Other work in the background

| What | Data | Time |
|---|---|---:|
| Filling the probe queue, one pass (D181) | 1 million torrents | 30.3 s, without its pauses; a step takes 143 ms (median) |
| Handing out 256 probes | the same | 7 ms |
| Forgetting old hashes, a step with nothing to delete (D173) | 2 million rows | 9.5 ms |
| The same, a step that deletes 37,500 rows | the same | 63 ms |
| Similar IMDb names, 20 at a time (D195) | generated titles | 0.55 to 0.68 s; before 2.3 to 2.6 s |
| Reading 500 names for a walk (D167) | 300,000 torrents | 5.8 ms |

### Search

| What | Data | Time |
|---|---|---:|
| Search in Postgres, as older versions did while the index was built | 3.2 million torrents | 0.7 to 138 s |
| Search in the index | the same | 26 ms (median) |
| Building the index | 514,285 torrents without file lists, unoptimised build | 68 s |

The first two rows were measured in October 2026 on the older schema. Since D185 every search uses the index.

### Hours of load on 10 million torrents

Two hours on 26 December 2026, on the same laptop: 10.4 million torrents and 20 million seen hashes at the start, most of them
generated, 22 GB, plus a search index of 5 GB. Postgres 18 with 2 GB of buffers waited for the disk (`fsync` on). A program played two crawl workers, one
seed checker and one person who searches. No crawl traffic left the machine.

| | Result |
|---|---:|
| Torrents stored | 12,000 a minute, 1.44 million in all |
| Hashes asked about by the workers | 60,000 a minute |
| Seed checks stored | 289,000 an hour |

| Request | Median | 95 % under | 99 % under | Slowest |
|---|---:|---:|---:|---:|
| Search by a word | 41 ms | 316 ms | 566 ms | 4.9 s |
| Search for `1080p` | 262 ms | 632 ms | 786 ms | 1.4 s |
| First page without a search | 359 ms | 739 ms | 991 ms | 1.9 s |
| One torrent | 10 ms | 40 ms | 87 ms | 0.6 s |
| Worker: 1,000 hashes, which are new | 192 ms | 1.5 s | 3.3 s | 7.9 s |
| Worker: 300 results | 70 ms | 168 ms | 234 ms | 7.8 s |
| Worker: take 500 seed checks | 405 ms | 3.6 s | 7.3 s | 10.6 s |
| Worker: return 500 seed checks | 203 ms | 1.5 s | 2.8 s | 8.5 s |

Three calls to `/api/v1/stats` of 2,520 failed at the time limit of 15 s; no other request failed. Three commits took more than 1 s, the longest 5.6 s.

**Most of the slow requests came with stalls of the laptop's disk.** In some minutes each read and flush took 5 to 10 times as long as in others,
without more data being moved. The same disk did this for days before the test, also when nearly idle. Heavy work of other programs
filled the processor in the second hour. On a disk without such stalls the slowest requests are **UNVERIFIED**.

The tables did not swell: `torrents` and `liveness` grew with the new torrents only, and the table of seen hashes stayed at
3.6 GB in the second hour. Whole days are **UNVERIFIED**.

### Copying an older database (D209)

1,025,001 generated torrents, 50,000 signed events and 142,857 header probes, with the default pauses, on a laptop
that was busy with other builds:

| Phase | Time | Rate |
|---|---:|---:|
| Torrents, files, seed state | 559 s | 1,830/s |
| Signed events | 75 s | 670/s |
| Header probes | 44 s | 3,200/s |
| Counters, `VACUUM (ANALYZE)` | 10 s | |
| Check | about 50 s | |
| **All** | **739 s** | |

**A real index of 2026**, copied on 26 December 2026 on the same laptop: 2,544,666 torrents, 470,863 signed events and 355,317 header
probes, 21 GB. Postgres 18 with 2 GB of buffers waited for the disk (`fsync` on), and the pause between batches was the
default. The laptop ran builds and tests at the same time.

| Phase | Time | Rate |
|---|---:|---:|
| Torrents, files, seed state | 36 min | 1,170/s |
| Signed events | 27 min | 240 to 280/s |
| Header probes | 72 s | 5,000/s |
| Counters, `VACUUM (ANALYZE)` | 20 s | |
| Check | about 2 min | |
| **All** | **67 min** | |

An earlier copy of the same data, with less going on beside it, took about 49 minutes. The new database has 7.2 GB, without IMDb and
anime data. 277 torrents were left out because the block list of today refuses them. The check found no difference without a
reason, and none in 10,000 random torrents that it compared field by field. The old index held no overrides, saved searches,
track corrections, reports or title links made by hand: only the tests cover those. One index on one computer.

**A dump of that database was restored** into an empty one: 4.5 minutes to write 2.7 GB, 4.3 minutes to read back. All 59 tables had
the same number of rows, every 50th torrent (about 51,000) was equal, and `migrate` accepted the result.


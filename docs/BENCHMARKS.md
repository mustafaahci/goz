# Benchmarks

## Versus Everything 1.5

Measured 2026-11-29 and 2026-11-30 on one machine: Ryzen 7 7800X3D, 31 GB RAM, NVMe SSD, Windows 11 Pro (build 26300). Four NTFS volumes, ~4.85M entries (C: 4.64M, F: 177k, D: 40k, E: 2.7k). Everything 1.5.0.1424b (portable, `es.exe` 1.1.1.40) and gozd were run one at a time with the same index options: folder sizes, fast size sort and fast date-modified sort on. Memory was sampled every 500 ms.

### Memory

Committed memory (private bytes) is what a process actually holds. Resident memory (working set, Task Manager's default Memory column) is the part of it in RAM at that moment, which Windows can page out and back in.

| | Everything 1.5 | goz |
| --- | ---: | ---: |
| Committed, idle after indexing | **400 MB** | 494 MB |
| Committed, idle after queries | **434 MB** | 512 MB |
| Resident, idle after indexing | 393 MB | **7 to 150 MB** |
| Resident, idle after queries | 428 MB | **~320 MB** |
| Committed, peak while building the index | **698 MB** | 848 to 866 MB |
| Desktop app (goz-gui), committed | in the process above | 6 MB |

Everything keeps its index resident; gozd trims its working set once indexing finishes, and the pages its queries and file activity touch come back as they are used. The peak row for goz was measured before the allocator change below.

goz commits more than Everything because its index stores more per entry, and that is what its query speed comes from: links from each name to every entry holding it (8 bytes an entry), from each folder to its children (12 bytes an entry, so a folder-scoped search costs the folder, not the disk), and a folded copy of every name so a search never folds while it runs (~59 MB on C:). `goz --status` prints the daemon's memory and a per-component breakdown of every index.

Until 2026-11-30 gozd committed 586 MB at idle (612 MB after queries) on this index: its allocator kept about 90 MB committed around the index's large and medium blocks. gozd now takes every block of 64 KB or more straight from the memory manager, which commits only the pages a block covers.

### Startup

| | Everything 1.5 | goz |
| --- | ---: | ---: |
| Time until results are complete | **3.0 s** (loads its saved database) | 30 to 32 s |
| First start, no database | 12.0 s* | 30 to 32 s |

goz keeps no index on disk: every start reads each volume's file table again. It answers queries from the moment it starts, flagged incomplete until every volume is indexed.

\*Everything's first build ran right after goz's, with the file tables already in the system cache.

### Queries

Wall time of `goz.exe` and `es.exe`, process start included, output to `NUL`; median of 3 runs (goz: median of 12 across two runs).

| Query | Everything 1.5 | goz |
| --- | ---: | ---: |
| `e -sort name` (~3M matches) | 11,560 ms | **1,520 ms** |
| `*.dll` | 376 ms | **56 ms** |
| `windows -sort size` | 495 ms | **62 ms** |
| `ext:jpg;png;gif -sort date-modified` | 779 ms | **87 ms** |
| `kernel32` | 68 ms | **24 ms** |

## Versus Everything 1.4

goz vs Everything 1.4.1.1032 (`es.exe` 1.1.0.30), same machine, each warm. Single substring term, `-sort name` on both, full result set, median of 6 runs after 2 warmups, interleaved. Median milliseconds; **bold** is faster.

| Query                    | Matches   | Everything (file) | goz (file) | Everything (pipe) | goz (pipe) |
| ------------------------ | --------: | ----------------: | ---------: | ----------------: | ---------: |
| `kernel32.dll`           | 38        | 47.5              | **27.0**   | 32.0              | **14.0**   |
| `.pdf`                   | 424       | 51.0              | **27.0**   | 39.5              | **14.5**   |
| `.config`                | 4,287     | 71.5              | **35.0**   | 44.0              | **18.5**   |
| `.mui`                   | 21,789    | 148.0             | **39.0**   | 93.5              | **26.5**   |
| `.dll`                   | 141,666   | 724.0             | **139.0**  | 416.5             | **119.0**  |
| `e` (~73% of all files)  | 2,884,148 | 14,700            | **2,394**  | 7,511             | **2,470**  |

Faster in every cell: 1.8x to 6.1x to a file, 2.3x to 3.5x piped.

### Folder-scoped queries

For the file-manager case (`-path <folder> <term> -n 200`), goz walks the folder's subtree via per-entry child chains instead of scanning the volume, so cost tracks the folder, not the disk. Scoped to a ~12k-entry Downloads, every query, from `invoice` to a single letter, answers in ~17 ms end-to-end vs `es.exe`'s ~26 ms. Broad single-letter scoped queries previously spiked to ~300 ms; the subtree walk made breadth irrelevant.

### Setup

Ryzen 7 7800X3D (8C/16T), 31 GB RAM, Windows 11 Pro 26200, NVMe SSD. 4 live NTFS volumes, ~3.97M entries (C: 3.77M, F: 176k, D: 24k, E: 2.7k). Counts agreed exactly on five of six queries; `e` differed by 0.03% (live churn between the interleaved runs). `WindowsApps` queries were excluded (Everything under-reports them here). Process spawn (~18-21 ms) is included in every number. Inside the daemon, a selective query is single-digit milliseconds (`cargo bench -p goz-core`).

### First page of a broad query

Measured 2026-10-31 with v0.4.0 on the same box (4.2M entries, `e` matches 3.05M of them), wall time of `goz.exe` including its ~15 ms process spawn, best of five:

| Query | v0.3.0 | v0.4.0 |
| ------------------------- | -----: | -----: |
| `goz -n 100 e` (name sort) | 183 ms | 51 ms |
| `goz -sortsize -n 100 e`  | 156 ms | 118 ms |
| `goz -sortpath -n 100 e`  | 429 ms | 399 ms |

The index keeps its distinct names in folded order (the same idea as Everything's fast sort, at 8 bytes per distinct name rather than per file, since names are interned). A name-sorted query whose predicates are decided by the name alone never builds a candidate list: it matches the ~1M distinct names, counts hits from each name's reference count, and walks the matched names in order until the page is full. Inside the daemon that page costs ~28 ms, of which the `memmem` pass over the 45 MB folded arena and the per-name bookkeeping are most; a page sorted by size or path still has to visit every matching entry. Names created after the order was built wait unranked and are placed by binary search until the tail merges them in (past 1024, or 0.1% of the names); `--status` shows how many are waiting.

### Memory (goz v0.3.0)

Same box, each index warm at ~3.97M entries. Superseded by the Everything 1.5 measurements above: the "resident idle" row was the moment after gozd trims its working set, and the index has since changed.

| Metric                                          | Everything | goz        |
| ----------------------------------------------- | ---------: | ---------: |
| Binaries shipped                                | **2.3 MB** | 4.1 MB     |
| Committed memory (private bytes)                | 527 MB     | **525 MB** |
| Resident RAM, idle after indexing               | 369 MB     | **12 MB**  |
| Resident RAM, steady after heavy querying       | 554 MB     | **215 MB** |
| Resident RAM, peak (full sorted export)         | 1.2 GB     | **0.56 GB** |
| Committed memory, peak (same query)             | 1.2 GB     | **0.71 GB** |

goz wins every memory row but one: the larger binary (a statically linked Rust build vs Everything's shared runtime).

The two peak rows for goz were re-measured on 2026-10-31 with v0.3.0 on a larger index (4.2M entries, 3.16M matches for `e`, sorted by name) by sampling the daemon's private bytes and working set every 15 ms during the export from an idle daemon; Everything's values are from the original run (2.88M matches). Before v0.3.0 the same export held every match's full path and a sort key per row and peaked at 1.5 GB committed; it now holds 16-byte references and builds each page's paths from the index, and no longer raises the process peak that the initial MFT read sets (about 1.0 GB committed on this index).

Since then the index itself has shrunk (5.1M entries replayed from a real listing with the `memsim` example): 443 MB used in 450 MB allocated when a volume goes live, where it was 468 in 492, and 481 MB of private bytes instead of 522. The scope index of folders takes 5 MB instead of 43, a build sized from the volume's MFT record count no longer passes through columns twice what they hold (its peak dropped from 830 to 483 MB allocated), and the buffers a live index must grow, its name order merges and its compactions are built while searches keep running: the longest a journal batch holds searches up went from 29 ms to 1.6 ms.

Why the resident footprint is small: filenames are interned (only ~31% are unique in the real world), entries carry a 4-byte name id, and paths are rebuilt from parent pointers. About 12 of the ~57 bytes per entry are the child chains that make folder-scoped queries cost the folder instead of the disk; this was a deliberate trade (~45 MB of committed memory for the folder-scoped speedup). After indexing, the daemon trims its working set once; set `GOZ_PIN_WORKING_SET=1` to pin the index resident instead. Verify any of this with `goz --status`, which prints the daemon's memory and a per-component breakdown of every index.

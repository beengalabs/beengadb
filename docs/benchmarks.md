# Benchmark results

sysbench 1.0.20 with its own scripts, unchanged, on BeengaDB, PostgreSQL 19.0 and MySQL 26.10.0. [bench/README.md](../bench/README.md) says how it is made fair, what it doesn't say, and how to run it yourself.

30 December 2026, one rented server (DigitalOcean c-16: 16 processors, Intel Xeon 8168, 32 GB), the three databases in turn on new data each time, sysbench on the same machine. 10 tables of 100,000 rows, which fit in memory. 10 seconds a run, the middle result shown.

The program measured has the sha256 that each results file names. The code here is a little newer: logins, error numbers and how results are sent to some drivers were changed since. It wasn't measured again.

## What to know before you use these numbers

- **They are small statements on small tables.** Tables larger than memory, large reports, and a client on another machine weren't measured.
- **The engine was tuned against these tests, on this kind of server.** Yours may differ. Run it there.
- **PostgreSQL and MySQL have the settings their manuals suggest** for a machine this size. They're in every results file. If you know better ones, open an issue.
- **`select_random_ranges` against PostgreSQL** is far ahead because it only counts, and an index here holds the counts. Don't read it as "31 times faster".
- **Five cases are close:** several writes in a transaction with 8 clients and safe commits (1.05), and four of the encrypted writes: both updates with 64 clients (1.03 and 1.04), and inserts with 64 and with 1 (1.06 and 1.07). Read them as level, or a little ahead.

## Commits that wait for the disk, and a disk that wasn't quiet

A safe commit waits for the disk, and a rented server's disk is shared with strangers. This one went back and forth between about 0.5 ms for a small write and 2.5 ms, and later 10. So the writes were run twice:

1. **All 30 cases, 3 repeats,** safe and encrypted, whatever the disk did. It was slow before about half of the runs (123 of 270, and 145). With safe commits another database was ahead in 2 of 30, and encrypted in 3 of 30. All five are inserts or several writes in a transaction.
2. **The 18 cases that write, again.** Before we started them we fixed the rule: each run waits up to 20 minutes for the disk to be under 0.8 ms, the same for all three databases, and no run is left out. Now BeengaDB was ahead in all 18, safe and encrypted.

The tables below take reads from run 1 and writes from run 2. Both are here in full.

- **Safe, run 2:** 5 repeats. 9 of its 270 runs began on a slow disk after the longest wait. All 9 were MySQL's, by chance, and at most 2 of its 5 in one case, so its middle result is from a quick disk.
- **Encrypted, run 2 was cut short:** 5 repeats were planned, and we stopped it at 136 of 270 runs because the disk stayed slow and the rented time ran out. Each case has 2 repeats of PostgreSQL's and 2 or 3 of the others'. 3 runs began on a slow disk, all BeengaDB's. Take these as less certain than the rest.

## Every commit safe on disk

Reads from run 1, writes from run 2.

| Test | Clients | BeengaDB | PostgreSQL | MySQL | Against PostgreSQL | Against MySQL |
|---|---|---|---|---|---|---|
| `oltp_point_select` | 1 | 38,858 | 24,670 | 22,632 | 1.58 | 1.72 |
| `oltp_point_select` | 8 | 177,296 | 128,201 | 110,168 | 1.38 | 1.61 |
| `oltp_point_select` | 64 | 247,256 | 175,283 | 154,233 | 1.41 | 1.60 |
| `select_random_points` | 1 | 1,162 | 940 | 563 | 1.24 | 2.07 |
| `select_random_points` | 8 | 116,485 | 100,521 | 42,501 | 1.16 | 2.74 |
| `select_random_points` | 64 | 176,536 | 141,204 | 68,282 | 1.25 | 2.59 |
| `select_random_ranges` | 1 | 12,786 | 412 | 855 | 31.03 | 14.95 |
| `select_random_ranges` | 8 | 89,402 | 14,690 | 43,289 | 6.09 | 2.07 |
| `select_random_ranges` | 64 | 132,468 | 24,849 | 85,274 | 5.33 | 1.55 |
| `oltp_read_only` | 1 | 1,689 | 1,007 | 914 | 1.68 | 1.85 |
| `oltp_read_only` | 8 | 7,449 | 5,468 | 4,696 | 1.36 | 1.59 |
| `oltp_read_only` | 64 | 11,135 | 7,852 | 6,984 | 1.42 | 1.59 |
| `oltp_read_write` | 1 | 674 | 523 | 240 | 1.29 | 2.81 |
| `oltp_read_write` | 8 | 3,332 | 2,756 | 1,370 | 1.21 | 2.43 |
| `oltp_read_write` | 64 | 5,658 | 4,850 | 3,893 | 1.17 | 1.45 |
| `oltp_write_only` | 1 | 1,309 | 1,092 | 516 | 1.20 | 2.54 |
| `oltp_write_only` | 8 | 6,703 | 6,406 | 1,967 | 1.05 | 3.41 |
| `oltp_write_only` | 64 | 22,710 | 16,624 | 9,360 | 1.37 | 2.43 |
| `oltp_update_index` | 1 | 1,771 | 1,600 | 844 | 1.11 | 2.10 |
| `oltp_update_index` | 8 | 11,537 | 6,905 | 3,406 | 1.67 | 3.39 |
| `oltp_update_index` | 64 | 51,563 | 43,098 | 12,667 | 1.20 | 4.07 |
| `oltp_update_non_index` | 1 | 1,782 | 1,591 | 1,146 | 1.12 | 1.56 |
| `oltp_update_non_index` | 8 | 11,430 | 6,865 | 3,889 | 1.66 | 2.94 |
| `oltp_update_non_index` | 64 | 54,367 | 44,260 | 13,399 | 1.23 | 4.06 |
| `oltp_insert` | 1 | 1,748 | 1,547 | 863 | 1.13 | 2.03 |
| `oltp_insert` | 8 | 11,167 | 6,816 | 4,585 | 1.64 | 2.44 |
| `oltp_insert` | 64 | 45,365 | 39,313 | 13,439 | 1.15 | 3.38 |
| `oltp_delete` | 1 | 3,621 | 3,105 | 1,307 | 1.17 | 2.77 |
| `oltp_delete` | 8 | 32,691 | 26,434 | 15,767 | 1.24 | 2.07 |
| `oltp_delete` | 64 | 195,184 | 128,346 | 59,918 | 1.52 | 3.26 |

## Encrypted, every commit safe on disk

Reads from run 1, writes from run 2, which was cut short.

| Test | Clients | BeengaDB | PostgreSQL | MySQL | Against PostgreSQL | Against MySQL |
|---|---|---|---|---|---|---|
| `oltp_point_select` | 1 | 29,889 | 18,036 | 16,625 | 1.66 | 1.80 |
| `oltp_point_select` | 8 | 126,009 | 89,099 | 76,010 | 1.41 | 1.66 |
| `oltp_point_select` | 64 | 184,473 | 128,627 | 112,470 | 1.43 | 1.64 |
| `select_random_points` | 1 | 974 | 842 | 523 | 1.16 | 1.86 |
| `select_random_points` | 8 | 79,854 | 72,516 | 36,482 | 1.10 | 2.19 |
| `select_random_points` | 64 | 136,720 | 108,136 | 59,858 | 1.26 | 2.28 |
| `select_random_ranges` | 1 | 11,658 | 382 | 848 | 30.52 | 13.75 |
| `select_random_ranges` | 8 | 67,475 | 13,742 | 35,430 | 4.91 | 1.90 |
| `select_random_ranges` | 64 | 111,511 | 22,922 | 70,728 | 4.86 | 1.58 |
| `oltp_read_only` | 1 | 1,307 | 766 | 722 | 1.71 | 1.81 |
| `oltp_read_only` | 8 | 5,287 | 4,027 | 3,433 | 1.31 | 1.54 |
| `oltp_read_only` | 64 | 8,356 | 5,955 | 5,380 | 1.40 | 1.55 |
| `oltp_read_write` | 1 | 575 | 436 | 211 | 1.32 | 2.72 |
| `oltp_read_write` | 8 | 2,713 | 2,285 | 1,193 | 1.19 | 2.27 |
| `oltp_read_write` | 64 | 4,593 | 3,896 | 3,271 | 1.18 | 1.40 |
| `oltp_write_only` | 1 | 1,128 | 946 | 464 | 1.19 | 2.43 |
| `oltp_write_only` | 8 | 6,620 | 4,893 | 1,880 | 1.35 | 3.52 |
| `oltp_write_only` | 64 | 18,119 | 13,949 | 7,037 | 1.30 | 2.57 |
| `oltp_update_index` | 1 | 1,555 | 1,406 | 945 | 1.11 | 1.65 |
| `oltp_update_index` | 8 | 9,715 | 6,587 | 3,382 | 1.47 | 2.87 |
| `oltp_update_index` | 64 | 41,888 | 40,635 | 10,825 | 1.03 | 3.87 |
| `oltp_update_non_index` | 1 | 1,560 | 1,423 | 839 | 1.10 | 1.86 |
| `oltp_update_non_index` | 8 | 9,760 | 6,588 | 3,680 | 1.48 | 2.65 |
| `oltp_update_non_index` | 64 | 43,325 | 41,741 | 11,157 | 1.04 | 3.88 |
| `oltp_insert` | 1 | 1,521 | 1,416 | 1,072 | 1.07 | 1.42 |
| `oltp_insert` | 8 | 9,648 | 6,685 | 4,541 | 1.44 | 2.12 |
| `oltp_insert` | 64 | 38,872 | 36,719 | 12,694 | 1.06 | 3.06 |
| `oltp_delete` | 1 | 2,972 | 2,605 | 1,684 | 1.14 | 1.77 |
| `oltp_delete` | 8 | 29,014 | 24,777 | 14,823 | 1.17 | 1.96 |
| `oltp_delete` | 64 | 162,338 | 98,018 | 49,355 | 1.66 | 3.29 |

## Commits not waiting for the disk

| Test | Clients | BeengaDB | PostgreSQL | MySQL | Against PostgreSQL | Against MySQL |
|---|---|---|---|---|---|---|
| `oltp_point_select` | 1 | 38,239 | 24,808 | 22,562 | 1.54 | 1.69 |
| `oltp_point_select` | 8 | 173,409 | 130,864 | 107,212 | 1.33 | 1.62 |
| `oltp_point_select` | 64 | 246,964 | 175,292 | 153,243 | 1.41 | 1.61 |
| `select_random_points` | 1 | 1,118 | 925 | 565 | 1.21 | 1.98 |
| `select_random_points` | 8 | 114,248 | 100,549 | 43,121 | 1.14 | 2.65 |
| `select_random_points` | 64 | 173,692 | 94,809 | 67,890 | 1.83 | 2.56 |
| `select_random_ranges` | 1 | 11,828 | 419 | 867 | 28.21 | 13.64 |
| `select_random_ranges` | 8 | 89,458 | 14,580 | 43,908 | 6.14 | 2.04 |
| `select_random_ranges` | 64 | 131,246 | 23,040 | 85,801 | 5.70 | 1.53 |
| `oltp_read_only` | 1 | 1,663 | 1,026 | 926 | 1.62 | 1.80 |
| `oltp_read_only` | 8 | 7,311 | 5,449 | 4,565 | 1.34 | 1.60 |
| `oltp_read_only` | 64 | 11,006 | 7,816 | 7,030 | 1.41 | 1.57 |
| `oltp_read_write` | 1 | 1,236 | 784 | 542 | 1.58 | 2.28 |
| `oltp_read_write` | 8 | 5,398 | 3,870 | 3,381 | 1.39 | 1.60 |
| `oltp_read_write` | 64 | 6,116 | 5,456 | 4,971 | 1.12 | 1.23 |
| `oltp_write_only` | 1 | 6,185 | 3,722 | 2,767 | 1.66 | 2.23 |
| `oltp_write_only` | 8 | 26,722 | 18,318 | 13,571 | 1.46 | 1.97 |
| `oltp_write_only` | 64 | 26,074 | 23,141 | 18,543 | 1.13 | 1.41 |
| `oltp_update_index` | 1 | 36,404 | 16,649 | 13,087 | 2.19 | 2.78 |
| `oltp_update_index` | 8 | 164,272 | 83,392 | 69,010 | 1.97 | 2.38 |
| `oltp_update_index` | 64 | 232,916 | 108,499 | 83,431 | 2.15 | 2.79 |
| `oltp_update_non_index` | 1 | 39,334 | 18,917 | 13,277 | 2.08 | 2.96 |
| `oltp_update_non_index` | 8 | 173,383 | 97,303 | 70,664 | 1.78 | 2.45 |
| `oltp_update_non_index` | 64 | 255,355 | 123,322 | 102,437 | 2.07 | 2.49 |
| `oltp_insert` | 1 | 32,699 | 13,927 | 15,316 | 2.35 | 2.13 |
| `oltp_insert` | 8 | 131,475 | 69,205 | 69,029 | 1.90 | 1.90 |
| `oltp_insert` | 64 | 191,049 | 92,352 | 84,008 | 2.07 | 2.27 |
| `oltp_delete` | 1 | 43,555 | 23,946 | 19,224 | 1.82 | 2.27 |
| `oltp_delete` | 8 | 202,585 | 126,425 | 96,022 | 1.60 | 2.11 |
| `oltp_delete` | 64 | 332,211 | 170,845 | 130,280 | 1.94 | 2.55 |

## Safe commits, run 1 whole

| Test | Clients | BeengaDB | PostgreSQL | MySQL | Against PostgreSQL | Against MySQL |
|---|---|---|---|---|---|---|
| `oltp_point_select` | 1 | 38,858 | 24,670 | 22,632 | 1.58 | 1.72 |
| `oltp_point_select` | 8 | 177,296 | 128,201 | 110,168 | 1.38 | 1.61 |
| `oltp_point_select` | 64 | 247,256 | 175,283 | 154,233 | 1.41 | 1.60 |
| `select_random_points` | 1 | 1,162 | 940 | 563 | 1.24 | 2.07 |
| `select_random_points` | 8 | 116,485 | 100,521 | 42,501 | 1.16 | 2.74 |
| `select_random_points` | 64 | 176,536 | 141,204 | 68,282 | 1.25 | 2.59 |
| `select_random_ranges` | 1 | 12,786 | 412 | 855 | 31.03 | 14.95 |
| `select_random_ranges` | 8 | 89,402 | 14,690 | 43,289 | 6.09 | 2.07 |
| `select_random_ranges` | 64 | 132,468 | 24,849 | 85,274 | 5.33 | 1.55 |
| `oltp_read_only` | 1 | 1,689 | 1,007 | 914 | 1.68 | 1.85 |
| `oltp_read_only` | 8 | 7,449 | 5,468 | 4,696 | 1.36 | 1.59 |
| `oltp_read_only` | 64 | 11,135 | 7,852 | 6,984 | 1.42 | 1.59 |
| `oltp_read_write` | 1 | 254 | 235 | 70 | 1.08 | 3.64 |
| `oltp_read_write` | 8 | 1,555 | 1,345 | 373 | 1.16 | 4.17 |
| `oltp_read_write` | 64 | 5,680 | 4,551 | 3,940 | 1.25 | 1.44 |
| `oltp_write_only` | 1 | 457 | 1,073 | 510 | 0.43 | 0.90 |
| `oltp_write_only` | 8 | 6,223 | 6,374 | 2,010 | 0.98 | 3.10 |
| `oltp_write_only` | 64 | 22,536 | 16,905 | 9,530 | 1.33 | 2.36 |
| `oltp_update_index` | 1 | 1,767 | 1,566 | 939 | 1.13 | 1.88 |
| `oltp_update_index` | 8 | 11,396 | 6,912 | 3,384 | 1.65 | 3.37 |
| `oltp_update_index` | 64 | 53,148 | 43,878 | 12,233 | 1.21 | 4.34 |
| `oltp_update_non_index` | 1 | 1,801 | 1,613 | 1,123 | 1.12 | 1.60 |
| `oltp_update_non_index` | 8 | 11,523 | 6,803 | 3,864 | 1.69 | 2.98 |
| `oltp_update_non_index` | 64 | 53,942 | 43,543 | 13,641 | 1.24 | 3.95 |
| `oltp_insert` | 1 | 1,743 | 1,531 | 865 | 1.14 | 2.02 |
| `oltp_insert` | 8 | 11,198 | 6,855 | 4,601 | 1.63 | 2.43 |
| `oltp_insert` | 64 | 42,984 | 39,987 | 13,638 | 1.07 | 3.15 |
| `oltp_delete` | 1 | 3,674 | 3,286 | 1,275 | 1.12 | 2.88 |
| `oltp_delete` | 8 | 32,619 | 26,888 | 15,864 | 1.21 | 2.06 |
| `oltp_delete` | 64 | 198,999 | 127,481 | 59,402 | 1.56 | 3.35 |

## Encrypted, run 1 whole

| Test | Clients | BeengaDB | PostgreSQL | MySQL | Against PostgreSQL | Against MySQL |
|---|---|---|---|---|---|---|
| `oltp_point_select` | 1 | 29,889 | 18,036 | 16,625 | 1.66 | 1.80 |
| `oltp_point_select` | 8 | 126,009 | 89,099 | 76,010 | 1.41 | 1.66 |
| `oltp_point_select` | 64 | 184,473 | 128,627 | 112,470 | 1.43 | 1.64 |
| `select_random_points` | 1 | 974 | 842 | 523 | 1.16 | 1.86 |
| `select_random_points` | 8 | 79,854 | 72,516 | 36,482 | 1.10 | 2.19 |
| `select_random_points` | 64 | 136,720 | 108,136 | 59,858 | 1.26 | 2.28 |
| `select_random_ranges` | 1 | 11,658 | 382 | 848 | 30.52 | 13.75 |
| `select_random_ranges` | 8 | 67,475 | 13,742 | 35,430 | 4.91 | 1.90 |
| `select_random_ranges` | 64 | 111,511 | 22,922 | 70,728 | 4.86 | 1.58 |
| `oltp_read_only` | 1 | 1,307 | 766 | 722 | 1.71 | 1.81 |
| `oltp_read_only` | 8 | 5,287 | 4,027 | 3,433 | 1.31 | 1.54 |
| `oltp_read_only` | 64 | 8,356 | 5,955 | 5,380 | 1.40 | 1.55 |
| `oltp_read_write` | 1 | 239 | 210 | 64 | 1.14 | 3.75 |
| `oltp_read_write` | 8 | 1,393 | 1,177 | 382 | 1.18 | 3.65 |
| `oltp_read_write` | 64 | 4,512 | 3,677 | 2,042 | 1.23 | 2.21 |
| `oltp_write_only` | 1 | 319 | 302 | 453 | 1.06 | 0.70 |
| `oltp_write_only` | 8 | 2,351 | 4,447 | 1,825 | 0.53 | 1.29 |
| `oltp_write_only` | 64 | 15,777 | 14,344 | 3,058 | 1.10 | 5.16 |
| `oltp_update_index` | 1 | 1,721 | 1,526 | 231 | 1.13 | 7.46 |
| `oltp_update_index` | 8 | 10,915 | 6,463 | 1,585 | 1.69 | 6.89 |
| `oltp_update_index` | 64 | 47,025 | 40,123 | 10,475 | 1.17 | 4.49 |
| `oltp_update_non_index` | 1 | 1,723 | 1,530 | 840 | 1.13 | 2.05 |
| `oltp_update_non_index` | 8 | 10,887 | 6,911 | 3,791 | 1.58 | 2.87 |
| `oltp_update_non_index` | 64 | 45,897 | 40,834 | 8,210 | 1.12 | 5.59 |
| `oltp_insert` | 1 | 1,704 | 1,369 | 1,165 | 1.24 | 1.46 |
| `oltp_insert` | 8 | 10,614 | 6,525 | 3,784 | 1.63 | 2.81 |
| `oltp_insert` | 64 | 35,831 | 36,633 | 7,332 | 0.98 | 4.89 |
| `oltp_delete` | 1 | 3,454 | 2,886 | 1,898 | 1.20 | 1.82 |
| `oltp_delete` | 8 | 30,048 | 25,049 | 14,634 | 1.20 | 2.05 |
| `oltp_delete` | 64 | 158,913 | 98,791 | 47,461 | 1.61 | 3.35 |

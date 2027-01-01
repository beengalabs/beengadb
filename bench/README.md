# Benchmarks anyone can run

`run.py` puts sysbench, the tool most database comparisons use, on BeengaDB, PostgreSQL and MySQL on the same machine. sysbench and its scripts are used as published, with nothing changed.

On a fresh Ubuntu 24.04 machine:

```
bash bench/setup.sh
python3 bench/run.py /srv/bench-1                      # every commit safe on disk
python3 bench/run.py /srv/bench-2 --commits fast       # the disk left to the system
python3 bench/run.py /srv/bench-3 --encrypted          # encrypted connections, and BeengaDB's files
```

With the usual settings each measures for 45 minutes: 10 tests, 3 numbers of clients, 3 repeats, 10 seconds each, on 3 databases. Filling the tables comes on top, and is done again before each run of deletes. For a quick look: `--rows 20000 --seconds 2 --reps 1 --threads 8`.

`python3 bench/run.py --help` has every option.

To see a results file as a table, with the middle of the repeats: `python3 bench/table.py bench/results/<file>.json`.

## What makes it fair

- One server runs at a time, with new data, and the order moves round from one repeat to the next.
- Each gets the same share of memory for its cache (25% of the machine; `--memory`).
- With `--commits safe`, all three answer a commit only once it is on disk. MySQL's binary log is off, because it would make MySQL write each commit twice.
- The disk is timed before every run (`disk_ms` in the results: the middle of 200 writes of 4 KB). A rented server's disk has slow spells, and safe commits follow it. If the times differ much, run it again with `--disk-ms 0.8`: every run then waits for the disk to be that quick before it begins, whichever database it is for.
- With `--encrypted`, each server refuses clients that aren't encrypted. Without it, none offers encryption. This matters because MySQL's client turns it on by itself when it can.
- PostgreSQL and MySQL have the settings their manuals suggest for a machine this size, listed in the results file. If you know better ones, tell us.

## What it doesn't say

- **`select_random_points` and `select_random_ranges` ask for something else with one client than with many.** sysbench gives about three quarters of the rows a value of `k` in the middle 1% of its range, and picks what to ask for the same way. One client asks right there; with 8, each has a part of the range to itself, mostly away from it. By sysbench's own way of picking, on 100,000 rows, a list of ten values finds about 760 rows with one client and 2 with eight, and ten ranges about 4,500 and 13. So the figures for one client are for queries that read many rows, and can't be set beside the others.
- The tables fit in memory. How each does when they don't isn't measured here.
- The client runs on the same machine unless `--client` names another, and takes processors from the server.
- **On a Mac the safe commits can't be compared.** BeengaDB and PostgreSQL are told to wait for the drive itself, and MySQL has no setting for that. Use Linux.
- These are sysbench results. They aren't TPC results, which are audited.

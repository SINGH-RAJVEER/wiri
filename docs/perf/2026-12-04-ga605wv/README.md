# Wiri resource measurements on the ROG Zephyrus G16

December 4, 2026, local time (UTC+05:30). The completed run lasted 195.55 seconds on Wiri 0.2.0 (commit `b270f2c`, daemon PID 3708). Earlier attempts crossed daemon restarts and yielded invalid fixture handles. The completed run verified all 12 fixture windows were managed and each capture produced a PNG.

## Machine configuration

| Component | Configuration |
| --- | --- |
| Laptop | ASUS ROG Zephyrus G16, GA605WV_GA605WV |
| OS | Windows 11 Home Single Language, 64-bit, build 26300 |
| CPU | AMD Ryzen AI 9 HX 370, 12 cores and 24 logical processors |
| RAM | 16 GiB class, 15,852,396 KiB visible to Windows (15.12 GiB) |
| GPUs | AMD Radeon 890M Graphics and NVIDIA GeForce RTX 4060 Laptop GPU |
| Active display | One Radeon-driven panel, 2560×1600 at 240 Hz, 100% scaling |
| Storage | Micron MTFDKBA1T0QFM-1BD1AABGB (1,024,203,640,320 bytes) and Crucial CT1000P3SSD8 (1,000,202,273,280 bytes) |

## Daemon readings by scenario

CPU is elapsed processor time divided by wall time, expressed as a percentage of one logical core. Divide by 24 for the machine-wide percentage. Peak interval CPU is the maximum between adjacent samples. Memory columns show the highest sampled values per phase.

| Scenario | Average CPU | Peak interval CPU | Private MiB | Resident MiB |
| --- | ---: | ---: | ---: | ---: |
| Idle baseline | 0.38% | 1.22% | 6.1 | 33.7 |
| IPC state queries | 0.84% | 2.01% | 6.1 | 33.7 |
| Workspace switching | 6.86% | 17.08% | 6.1 | 33.6 |
| Overview transitions | 32.34% | 37.20% | 37.2 | 63.7 |
| Overview held open | 3.83% | 13.05% | 37.3 | 63.7 |
| Burst of 12 windows | 1.65% | 9.33% | 5.9 | 32.7 |
| Overview with 12 test windows | 1.32% | 7.18% | 37.3 | 64.0 |
| Window screenshot to disk | 10.92% | 16.16% | 34.3 | 58.6 |
| Focus with event subscriber | 2.61% | 4.52% | 46.8 | 86.9 |
| Sustained mixed layout and overview | 18.24% | 42.12% | 38.2 | 65.3 |
| Close 12 windows | 0.85% | 3.46% | 38.1 | 65.2 |
| Settings launch and open | 0.62% | 3.85% | 6.9 | 34.1 |
| Idle after activity | 0.21% | 0.96% | 6.5 | 33.7 |

The daemon and Win-key helper averaged **53.93 MiB resident**, about **0.35%** of visible RAM. The daemon averaged 45.51 MiB and the helper 8.42 MiB, using interval-weighted working sets within each phase. Combined idle means were 44.47 MiB before and 42.16 MiB after activity. Working sets can include shared pages. Measuring the system-wide RAM increase would require a matched run with Wiri stopped.

- **Win-key helper.** 30.4 MiB peak private memory, 10.8 MiB peak resident memory, and 0.40% of one core at its highest phase average.
- **Settings process.** 3.1 MiB private and 16.8 MiB resident. No CPU-time increase was resolved during its sampled open interval. Launch work before the first sample falls outside that reading.
- **GPU.** Wiri reported 18 MiB shared GPU memory at baseline and a peak of 126 MiB from screenshot capture onward, including final idle. Dedicated memory was zero and no active engine was observed in daemon samples.
- **Process I/O.** Sustained mixed activity read 1,559,363 bytes and wrote 35,403 bytes. Six screenshot requests recorded 135,780 bytes of process writes, with a final PNG of 22,110 bytes. The collector removed the test PNG. Process I/O includes named-pipe traffic.
- **Windows objects and pools.** The daemon peaked at 297 handles, 20 threads, 16 GDI objects and 42 USER objects. Kernel pool peaks were 368,656 bytes paged and 20,008 bytes nonpaged.
- **Network.** Twelve socket snapshots showed zero TCP or UDP endpoints for the daemon and helper. Five Settings snapshots also showed zero endpoints.
- **Disk footprint.** The install occupied 25,059,488 logical bytes (23.9 MiB). Local data used 124,833,642 bytes (119.1 MiB), mostly recovery files and two previous builds. Roaming data used 28,807 bytes.
- **Desktop Window Manager.** A separate 45-sample series averaged 4.15% of one core, peaking at 23.17% over a sampled interval. Its working set averaged 170.8 MiB and peaked at 269.5 MiB. These counters cover the shared desktop compositor.

## Collection and limits

The collector sampled elapsed process CPU time, working sets, private and virtual memory, process I/O, kernel pools, threads, handles and GUI objects around IPC-driven phases. GPU counters were queried by PID. The phases typically yielded one sample every one to two seconds. Empty CSV fields indicate an unavailable reading. Zero represents the value observed at the counter's resolution.

Windows rejected the detailed WPR trace with error `0xc5585011`. Physical disk attribution, registry activity, network traffic between snapshots and power remain unverified. Cold startup, multi-monitor behavior, physical keyboard and pointer input, and long-duration memory growth also fall outside this run.

- [Per-scenario counter summary](summary.csv)
- [Raw process samples](samples.csv)
- [Scenario timing and fixture verification](events.csv)
- [Supplemental Windows process counters](windows-process-counters.csv)
- [Desktop Window Manager samples](dwm-context.csv)
- [Socket snapshots](socket-snapshots.csv)
- [Storage footprint](storage-footprint.csv)


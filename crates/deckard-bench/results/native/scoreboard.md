# PearTube vs Deckard’s FFmpeg fork — CPU playback

**0 of 117 metrics reached 2×** (117 valid). Compare the unpaced headless player with a software decode loop, not the Windows app or a renderer. See `crates/deckard-bench/run.sh` for the pinned libraries, fixtures and build flags.

PT advantage is PearTube fps divided by Deckard fps, or Deckard cost divided by PearTube cost. CPU time includes all process threads. Seek timings measure cold landings, not cached previews. Count output pictures separately: a decoder can process reference pictures without outputting them.

Opt-in build: the engine uses stock libavcodec for H.264 and HEVC, and libdav1d for AV1. Linux size includes the engine and its linked FFmpeg libraries.

Machine: Intel(R) Atom(TM) CPU C3758 @ 2.20GHz (8 threads), software decode on both sides. n = 3 per side per case, alternating order, medians.
PearTube: stock libavcodec. Decode timing starts after 17 frames (16 checked by MD5, then one unmeasured frame on each side).

Relative to Deckard, PearTube delivered 103.29% of the throughput and used 99.71% of the CPU time for the same video duration (geometric means of valid case medians).
CPU parity: 4/12 cases met or beat Deckard on both fps and CPU time (12 valid). Compare the unrounded medians. PASS below requires 2× on the individual metric.

Last batch: start `13:20:14 up 15:07,  2 users,  load average: 1.34, 2.76, 3.38`; end `13:29:32 up 15:16,  2 users,  load average: 5.38, 4.54, 3.94`.
1-min load at each run start: min 1.3, median 2.2, max 6.5.

| metric | case | PearTube | Deckard | stock 9.1 | PT advantage | verdict | lever |
|---|---|---:|---:|---:|---:|---|---|
| decode (fps) | av1_1080p10.mkv (1920x1080 10-bit, 180 frames) | 152.8 | 145.1 | 142.4 | 1.05x | FAIL (needs 1.90x more) | compare with stock to separate the cost of the player from the cost of the codec |
| CPU-s / min (s) | av1_1080p10.mkv (1920x1080 10-bit, 180 frames) | 86.10 | 91.47 | 92.43 | 1.06x | FAIL (needs 1.88x more) | compare with stock to separate the cost of the player from the cost of the codec |
| peak RSS (MiB) | av1_1080p10.mkv (1920x1080 10-bit, 180 frames) | 152.4 | 139.2 | 137.8 | 0.91x | FAIL (needs 2.19x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | av1_1080p10.mkv (1920x1080 10-bit, 180 frames) | 150.5 | 137.2 | 135.9 | 0.91x | FAIL (needs 2.19x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | av1_1080p8.mkv (1920x1080 8-bit, 180 frames) | 182.4 | 174.6 | 173.0 | 1.04x | FAIL (needs 1.91x more) | compare with stock to separate the cost of the player from the cost of the codec |
| CPU-s / min (s) | av1_1080p8.mkv (1920x1080 8-bit, 180 frames) | 71.13 | 73.59 | 75.18 | 1.03x | FAIL (needs 1.93x more) | compare with stock to separate the cost of the player from the cost of the codec |
| peak RSS (MiB) | av1_1080p8.mkv (1920x1080 8-bit, 180 frames) | 96.6 | 79.7 | 79.6 | 0.82x | FAIL (needs 2.43x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | av1_1080p8.mkv (1920x1080 8-bit, 180 frames) | 94.8 | 77.7 | 77.6 | 0.82x | FAIL (needs 2.44x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | av1_4k10.mkv (3840x2160 10-bit, 90 frames) | 60.7 | 58.1 | 58.1 | 1.04x | FAIL (needs 1.91x more) | compare with stock to separate the cost of the player from the cost of the codec |
| CPU-s / min (s) | av1_4k10.mkv (3840x2160 10-bit, 90 frames) | 244.88 | 253.54 | 250.07 | 1.04x | FAIL (needs 1.93x more) | compare with stock to separate the cost of the player from the cost of the codec |
| peak RSS (MiB) | av1_4k10.mkv (3840x2160 10-bit, 90 frames) | 511.1 | 507.4 | 507.3 | 0.99x | FAIL (needs 2.01x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | av1_4k10.mkv (3840x2160 10-bit, 90 frames) | 509.2 | 505.4 | 505.3 | 0.99x | FAIL (needs 2.01x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | av1_4k8.mkv (3840x2160 8-bit, 90 frames) | 79.5 | 78.4 | 76.9 | 1.02x | FAIL (needs 1.97x more) | compare with stock to separate the cost of the player from the cost of the codec |
| CPU-s / min (s) | av1_4k8.mkv (3840x2160 8-bit, 90 frames) | 185.40 | 185.10 | 188.98 | 1.00x | FAIL (needs 2.00x more) | compare with stock to separate the cost of the player from the cost of the codec |
| peak RSS (MiB) | av1_4k8.mkv (3840x2160 8-bit, 90 frames) | 305.2 | 286.0 | 285.6 | 0.94x | FAIL (needs 2.13x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | av1_4k8.mkv (3840x2160 8-bit, 90 frames) | 303.2 | 283.9 | 283.7 | 0.94x | FAIL (needs 2.14x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | h264_1080p10.mkv (1920x1080 10-bit, 180 frames) | 426.0 | 395.4 | 382.2 | 1.08x | FAIL (needs 1.86x more) | compare with stock to separate the cost of the player from the cost of the codec |
| CPU-s / min (s) | h264_1080p10.mkv (1920x1080 10-bit, 180 frames) | 54.65 | 53.06 | 53.91 | 0.97x | FAIL (needs 2.06x more) | compare with stock to separate the cost of the player from the cost of the codec |
| peak RSS (MiB) | h264_1080p10.mkv (1920x1080 10-bit, 180 frames) | 136.2 | 124.4 | 123.8 | 0.91x | FAIL (needs 2.19x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | h264_1080p10.mkv (1920x1080 10-bit, 180 frames) | 134.3 | 122.3 | 121.9 | 0.91x | FAIL (needs 2.20x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | h264_1080p8.mkv (1920x1080 8-bit, 180 frames) | 489.4 | 410.0 | 424.3 | 1.19x | FAIL (needs 1.68x more) | compare with stock to separate the cost of the player from the cost of the codec |
| CPU-s / min (s) | h264_1080p8.mkv (1920x1080 8-bit, 180 frames) | 49.43 | 50.14 | 48.65 | 1.01x | FAIL (needs 1.97x more) | compare with stock to separate the cost of the player from the cost of the codec |
| peak RSS (MiB) | h264_1080p8.mkv (1920x1080 8-bit, 180 frames) | 99.3 | 81.6 | 81.2 | 0.82x | FAIL (needs 2.44x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | h264_1080p8.mkv (1920x1080 8-bit, 180 frames) | 97.4 | 79.6 | 79.3 | 0.82x | FAIL (needs 2.45x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | h264_4k10.mkv (3840x2160 10-bit, 90 frames) | 136.3 | 133.0 | 126.6 | 1.02x | FAIL (needs 1.95x more) | compare with stock to separate the cost of the player from the cost of the codec |
| CPU-s / min (s) | h264_4k10.mkv (3840x2160 10-bit, 90 frames) | 178.27 | 177.12 | 187.83 | 0.99x | FAIL (needs 2.01x more) | compare with stock to separate the cost of the player from the cost of the codec |
| peak RSS (MiB) | h264_4k10.mkv (3840x2160 10-bit, 90 frames) | 421.2 | 451.3 | 450.9 | 1.07x | FAIL (needs 1.87x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | h264_4k10.mkv (3840x2160 10-bit, 90 frames) | 419.3 | 449.3 | 449.0 | 1.07x | FAIL (needs 1.87x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | h264_4k8.mkv (3840x2160 8-bit, 90 frames) | 146.7 | 135.4 | 137.6 | 1.08x | FAIL (needs 1.85x more) | compare with stock to separate the cost of the player from the cost of the codec |
| CPU-s / min (s) | h264_4k8.mkv (3840x2160 8-bit, 90 frames) | 171.37 | 170.02 | 166.79 | 0.99x | FAIL (needs 2.02x more) | compare with stock to separate the cost of the player from the cost of the codec |
| peak RSS (MiB) | h264_4k8.mkv (3840x2160 8-bit, 90 frames) | 288.2 | 284.1 | 284.0 | 0.99x | FAIL (needs 2.03x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | h264_4k8.mkv (3840x2160 8-bit, 90 frames) | 286.3 | 282.1 | 282.0 | 0.99x | FAIL (needs 2.03x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | hevc_1080p10.mkv (1920x1080 10-bit, 180 frames) | 193.4 | 203.6 | 203.9 | 0.95x | FAIL (needs 2.10x more) | compare with stock to separate the cost of the player from the cost of the codec |
| CPU-s / min (s) | hevc_1080p10.mkv (1920x1080 10-bit, 180 frames) | 92.46 | 91.15 | 90.08 | 0.99x | FAIL (needs 2.03x more) | compare with stock to separate the cost of the player from the cost of the codec |
| peak RSS (MiB) | hevc_1080p10.mkv (1920x1080 10-bit, 180 frames) | 172.3 | 158.4 | 158.3 | 0.92x | FAIL (needs 2.18x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | hevc_1080p10.mkv (1920x1080 10-bit, 180 frames) | 170.4 | 156.4 | 156.3 | 0.92x | FAIL (needs 2.18x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | hevc_1080p8.mkv (1920x1080 8-bit, 180 frames) | 220.7 | 221.1 | 218.6 | 1.00x | FAIL (needs 2.00x more) | compare with stock to separate the cost of the player from the cost of the codec |
| CPU-s / min (s) | hevc_1080p8.mkv (1920x1080 8-bit, 180 frames) | 71.72 | 70.49 | 70.88 | 0.98x | FAIL (needs 2.03x more) | compare with stock to separate the cost of the player from the cost of the codec |
| peak RSS (MiB) | hevc_1080p8.mkv (1920x1080 8-bit, 180 frames) | 129.3 | 111.4 | 111.3 | 0.86x | FAIL (needs 2.32x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | hevc_1080p8.mkv (1920x1080 8-bit, 180 frames) | 127.4 | 109.4 | 109.4 | 0.86x | FAIL (needs 2.33x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | hevc_4k10.mkv (3840x2160 10-bit, 90 frames) | 70.8 | 73.7 | 71.7 | 0.96x | FAIL (needs 2.08x more) | compare with stock to separate the cost of the player from the cost of the codec |
| CPU-s / min (s) | hevc_4k10.mkv (3840x2160 10-bit, 90 frames) | 299.91 | 291.99 | 293.96 | 0.97x | FAIL (needs 2.05x more) | compare with stock to separate the cost of the player from the cost of the codec |
| peak RSS (MiB) | hevc_4k10.mkv (3840x2160 10-bit, 90 frames) | 609.2 | 606.6 | 606.4 | 1.00x | FAIL (needs 2.01x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | hevc_4k10.mkv (3840x2160 10-bit, 90 frames) | 607.3 | 604.6 | 604.4 | 1.00x | FAIL (needs 2.01x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | hevc_4k8.mkv (3840x2160 8-bit, 90 frames) | 90.6 | 93.4 | 91.9 | 0.97x | FAIL (needs 2.06x more) | compare with stock to separate the cost of the player from the cost of the codec |
| CPU-s / min (s) | hevc_4k8.mkv (3840x2160 8-bit, 90 frames) | 221.92 | 220.84 | 220.37 | 1.00x | FAIL (needs 2.01x more) | compare with stock to separate the cost of the player from the cost of the codec |
| peak RSS (MiB) | hevc_4k8.mkv (3840x2160 8-bit, 90 frames) | 439.4 | 418.3 | 418.3 | 0.95x | FAIL (needs 2.10x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | hevc_4k8.mkv (3840x2160 8-bit, 90 frames) | 437.5 | 416.3 | 416.3 | 0.95x | FAIL (needs 2.10x more) | measure retained packets, decoder buffers and pictures in flight |
| open (ms) | av1_1080p10.mkv | 70.1 | 35.0 | 32.1 | 0.50x | FAIL (needs 4.00x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_1080p8.mkv | 62.2 | 26.2 | 26.1 | 0.42x | FAIL (needs 4.75x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_4k10.mkv | 119.9 | 79.0 | 85.6 | 0.66x | FAIL (needs 3.03x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_4k10.mp4 | 127.5 | 80.6 | 83.9 | 0.63x | FAIL (needs 3.16x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_4k8.mkv | 98.0 | 62.8 | 62.2 | 0.64x | FAIL (needs 3.12x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_opus.mkv | 40.9 | 6.7 | 6.7 | 0.16x | FAIL (needs 12.13x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | h264_1080p10.mkv | 108.9 | 79.8 | 103.9 | 0.73x | FAIL (needs 2.73x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | h264_1080p8.mkv | 88.5 | 50.8 | 74.6 | 0.57x | FAIL (needs 3.49x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | h264_1080p8.mp4 | 90.6 | 57.9 | 76.6 | 0.64x | FAIL (needs 3.13x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | h264_4k10.mkv | 248.4 | 230.2 | 296.0 | 0.93x | FAIL (needs 2.16x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | h264_4k8.mkv | 195.7 | 164.9 | 224.8 | 0.84x | FAIL (needs 2.37x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc10_eac3.mkv | 42.8 | 7.9 | 8.0 | 0.19x | FAIL (needs 10.78x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc_1080p10.mkv | 121.1 | 81.8 | 81.5 | 0.68x | FAIL (needs 2.96x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc_1080p8.mkv | 95.8 | 51.9 | 61.8 | 0.54x | FAIL (needs 3.69x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc_4k10.mkv | 299.8 | 247.2 | 270.3 | 0.82x | FAIL (needs 2.43x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc_4k10.mp4 | 298.3 | 251.2 | 261.2 | 0.84x | FAIL (needs 2.37x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc_4k8.mkv | 239.7 | 180.8 | 185.7 | 0.75x | FAIL (needs 2.65x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | jf_4k_av1_hdr10_40m.mp4 | 126.6 | 74.9 | 74.5 | 0.59x | FAIL (needs 3.38x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_4k10.mkv (80 ms RTT, 5 MB/s) | 616.9 | 188.5 | 187.2 | 0.31x | FAIL (needs 6.55x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_4k10.mp4 (80 ms RTT, 5 MB/s) | 527.5 | 376.2 | 378.1 | 0.71x | FAIL (needs 2.80x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_opus.mkv (80 ms RTT, 5 MB/s) | 355.5 | 103.2 | 103.5 | 0.29x | FAIL (needs 6.89x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | h264_1080p8.mkv (80 ms RTT, 5 MB/s) | 613.3 | 164.7 | 176.5 | 0.27x | FAIL (needs 7.45x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | h264_1080p8.mp4 (80 ms RTT, 5 MB/s) | 493.9 | 348.5 | 367.4 | 0.71x | FAIL (needs 2.83x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc10_eac3.mkv (80 ms RTT, 5 MB/s) | 364.9 | 105.2 | 105.4 | 0.29x | FAIL (needs 6.94x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc_4k10.mkv (80 ms RTT, 5 MB/s) | 827.0 | 357.7 | 373.8 | 0.43x | FAIL (needs 4.62x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc_4k10.mp4 (80 ms RTT, 5 MB/s) | 731.6 | 535.7 | 555.7 | 0.73x | FAIL (needs 2.73x more) | measure time to first packet and time to first decoded picture separately |
| seek (ms) | av1_1080p8.mkv → 25% | 320.3 | 275.3 | 686.3 | 0.86x | FAIL (needs 2.33x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_1080p8.mkv → 25% | 17.00 | 2.00 | 61.00 | 0.12x | FAIL (needs 17.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | av1_1080p8.mkv → 50% | 563.0 | 459.5 | 1295 | 0.82x | FAIL (needs 2.45x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_1080p8.mkv → 50% | 32.00 | 2.00 | 121.00 | 0.06x | FAIL (needs 32.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | av1_1080p8.mkv → 90% | 863.9 | 701.8 | 2485 | 0.81x | FAIL (needs 2.46x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_1080p8.mkv → 90% | 56.00 | 2.00 | 217.00 | 0.04x | FAIL (needs 56.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | av1_4k10.mkv → 25% | 816.8 | 595.7 | 1409 | 0.73x | FAIL (needs 2.74x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_4k10.mkv → 25% | 17.00 | 2.00 | 61.00 | 0.12x | FAIL (needs 17.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | av1_4k10.mkv → 50% | 1390 | 1020 | 2543 | 0.73x | FAIL (needs 2.73x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_4k10.mkv → 50% | 32.00 | 2.00 | 121.00 | 0.06x | FAIL (needs 32.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | av1_4k10.mkv → 90% | 2221 | 1616 | 4255 | 0.73x | FAIL (needs 2.75x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_4k10.mkv → 90% | 56.00 | 2.00 | 217.00 | 0.04x | FAIL (needs 56.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | av1_4k10.mp4 → 50% | 1394 | 1021 | 2548 | 0.73x | FAIL (needs 2.73x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_4k10.mp4 → 50% | 32.00 | 2.00 | 121.00 | 0.06x | FAIL (needs 32.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | h264_1080p8.mkv → 25% | 123.5 | 165.2 | 152.7 | 1.34x | FAIL (needs 1.49x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | h264_1080p8.mkv → 25% | 32.00 | 32.00 | 32.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | h264_1080p8.mkv → 50% | 185.8 | 272.6 | 276.2 | 1.47x | FAIL (needs 1.36x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | h264_1080p8.mkv → 50% | 62.00 | 62.00 | 62.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | h264_1080p8.mkv → 90% | 283.0 | 448.1 | 440.3 | 1.58x | FAIL (needs 1.26x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | h264_1080p8.mkv → 90% | 110.00 | 110.00 | 110.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | h264_1080p8.mp4 → 50% | 181.1 | 283.8 | 266.7 | 1.57x | FAIL (needs 1.28x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | h264_1080p8.mp4 → 50% | 62.00 | 62.00 | 62.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | hevc_1080p8.mkv → 25% | 344.5 | 372.4 | 387.6 | 1.08x | FAIL (needs 1.85x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | hevc_1080p8.mkv → 25% | 25.00 | 25.00 | 25.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | hevc_1080p8.mkv → 50% | 502.9 | 651.0 | 626.3 | 1.29x | FAIL (needs 1.54x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | hevc_1080p8.mkv → 50% | 49.00 | 49.00 | 49.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | hevc_1080p8.mkv → 90% | 841.6 | 1032 | 1031 | 1.23x | FAIL (needs 1.63x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | hevc_1080p8.mkv → 90% | 88.00 | 88.00 | 88.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | hevc_4k10.mkv → 25% | 827.5 | 1150 | 1164 | 1.39x | FAIL (needs 1.44x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | hevc_4k10.mkv → 25% | 25.00 | 25.00 | 25.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | hevc_4k10.mkv → 50% | 1268 | 1987 | 1991 | 1.57x | FAIL (needs 1.28x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | hevc_4k10.mkv → 50% | 49.00 | 49.00 | 49.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | hevc_4k10.mkv → 90% | 2026 | 3270 | 3288 | 1.61x | FAIL (needs 1.24x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | hevc_4k10.mkv → 90% | 88.00 | 88.00 | 88.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | jf_4k_av1_hdr10_40m.mp4 → 13.7s | 1855 | 1802 | 3209 | 0.97x | FAIL (needs 2.06x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | jf_4k_av1_hdr10_40m.mp4 → 13.7s | 91.00 | 91.00 | 181.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | av1_4k10.mkv → 50% (80 ms RTT, 5 MB/s) | 2076 | 1293 | 2789 | 0.62x | FAIL (needs 3.21x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_4k10.mkv → 50% (80 ms RTT, 5 MB/s) | 32.00 | 2.00 | 121.00 | 0.06x | FAIL (needs 32.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | h264_1080p8.mp4 → 50% (80 ms RTT, 5 MB/s) | 538.7 | 554.4 | 544.8 | 1.03x | FAIL (needs 1.94x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | h264_1080p8.mp4 → 50% (80 ms RTT, 5 MB/s) | 62.00 | 62.00 | 62.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | hevc_4k10.mkv → 50% (80 ms RTT, 5 MB/s) | 1776 | 2172 | 2198 | 1.22x | FAIL (needs 1.64x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | hevc_4k10.mkv → 50% (80 ms RTT, 5 MB/s) | 49.00 | 49.00 | 49.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| size (stripped) (MiB) | linux-x86_64 | 32.0 | 14.9 | 14.9 | 0.47x | FAIL (needs 4.29x more) | compare linked decoder sets and shared libraries |

| metric | rows | PASS | geomean advantage |
|---|---:|---:|---:|
| decode | 12 | 0 | 1.03x |
| CPU-s / min | 12 | 0 | 1.00x |
| peak RSS | 12 | 0 | 0.93x |
| peak PSS | 12 | 0 | 0.93x |
| open | 26 | 0 | 0.52x |
| seek | 21 | 0 | 1.06x |
| seek frames out | 21 | 0 | 0.35x |
| size (stripped) | 1 | 0 | 0.47x |

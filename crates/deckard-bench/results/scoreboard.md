# PearTube vs Deckard’s FFmpeg fork — CPU playback

**0 of 119 metrics reached 2×** (119 valid). Compare the unpaced headless player with a software decode loop, not the Windows app or a renderer. See `crates/deckard-bench/run.sh` for the pinned libraries, fixtures and build flags.

PT advantage is PearTube fps divided by Deckard fps, or Deckard cost divided by PearTube cost. CPU time includes all process threads. Seek timings measure cold landings, not cached previews. Count output pictures separately: a decoder can process reference pictures without outputting them.

Machine: Intel(R) Atom(TM) CPU C3758 @ 2.20GHz (8 threads), software decode on both sides. n = 3 per side per case, alternating order, medians.
PearTube: Rust. Decode timing starts after 17 frames (16 checked by MD5, then one unmeasured frame on each side).

Relative to Deckard, PearTube delivered 15.96% of the throughput and used 696.07% of the CPU time for the same video duration (geometric means of valid case medians).
CPU parity: 0/12 cases met or beat Deckard on both fps and CPU time (12 valid). Compare the unrounded medians. PASS below requires 2× on the individual metric.

Last batch: start `13:08:48 up 14:56,  2 users,  load average: 2.78, 3.76, 3.39`; end `13:12:11 up 14:59,  2 users,  load average: 4.75, 4.38, 3.73`.
1-min load at each run start: min 1.3, median 4.2, max 6.5.

| metric | case | PearTube | Deckard | stock 9.1 | PT advantage | verdict | lever |
|---|---|---:|---:|---:|---:|---|---|
| decode (fps) | av1_1080p10.mkv (1920x1080 10-bit, 180 frames) | 26.1 | 143.6 | 141.4 | 0.18x | FAIL (needs 11.02x more) | profile motion compensation, inverse transforms and loop filters |
| CPU-s / min (s) | av1_1080p10.mkv (1920x1080 10-bit, 180 frames) | 601.48 | 92.23 | 95.42 | 0.15x | FAIL (needs 13.04x more) | profile motion compensation, inverse transforms and loop filters |
| peak RSS (MiB) | av1_1080p10.mkv (1920x1080 10-bit, 180 frames) | 396.6 | 138.2 | 138.7 | 0.35x | FAIL (needs 5.74x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | av1_1080p10.mkv (1920x1080 10-bit, 180 frames) | 394.7 | 136.2 | 136.7 | 0.34x | FAIL (needs 5.80x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | av1_1080p8.mkv (1920x1080 8-bit, 180 frames) | 24.2 | 164.1 | 172.0 | 0.15x | FAIL (needs 13.59x more) | profile motion compensation, inverse transforms and loop filters |
| CPU-s / min (s) | av1_1080p8.mkv (1920x1080 8-bit, 180 frames) | 647.89 | 79.44 | 73.36 | 0.12x | FAIL (needs 16.31x more) | profile motion compensation, inverse transforms and loop filters |
| peak RSS (MiB) | av1_1080p8.mkv (1920x1080 8-bit, 180 frames) | 288.0 | 79.5 | 80.2 | 0.28x | FAIL (needs 7.25x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | av1_1080p8.mkv (1920x1080 8-bit, 180 frames) | 286.1 | 77.5 | 78.2 | 0.27x | FAIL (needs 7.38x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | av1_4k10.mkv (3840x2160 10-bit, 90 frames) | 6.9 | 57.8 | 59.5 | 0.12x | FAIL (needs 16.77x more) | profile motion compensation, inverse transforms and loop filters |
| CPU-s / min (s) | av1_4k10.mkv (3840x2160 10-bit, 90 frames) | 1836.36 | 256.59 | 248.36 | 0.14x | FAIL (needs 14.31x more) | profile motion compensation, inverse transforms and loop filters |
| peak RSS (MiB) | av1_4k10.mkv (3840x2160 10-bit, 90 frames) | 1367.6 | 507.5 | 507.2 | 0.37x | FAIL (needs 5.39x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | av1_4k10.mkv (3840x2160 10-bit, 90 frames) | 1365.6 | 505.4 | 505.3 | 0.37x | FAIL (needs 5.40x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | av1_4k8.mkv (3840x2160 8-bit, 90 frames) | 7.4 | 77.3 | 77.2 | 0.10x | FAIL (needs 20.82x more) | profile motion compensation, inverse transforms and loop filters |
| CPU-s / min (s) | av1_4k8.mkv (3840x2160 8-bit, 90 frames) | 1674.52 | 187.55 | 187.18 | 0.11x | FAIL (needs 17.86x more) | profile motion compensation, inverse transforms and loop filters |
| peak RSS (MiB) | av1_4k8.mkv (3840x2160 8-bit, 90 frames) | 1188.6 | 285.9 | 285.7 | 0.24x | FAIL (needs 8.32x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | av1_4k8.mkv (3840x2160 8-bit, 90 frames) | 1186.7 | 283.8 | 283.7 | 0.24x | FAIL (needs 8.36x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | h264_1080p10.mkv (1920x1080 10-bit, 180 frames) | 61.4 | 396.5 | 386.2 | 0.15x | FAIL (needs 12.91x more) | profile motion compensation, transforms, deblocking and CABAC |
| CPU-s / min (s) | h264_1080p10.mkv (1920x1080 10-bit, 180 frames) | 398.56 | 53.39 | 54.23 | 0.13x | FAIL (needs 14.93x more) | profile motion compensation, transforms, deblocking and CABAC |
| peak RSS (MiB) | h264_1080p10.mkv (1920x1080 10-bit, 180 frames) | 376.6 | 124.1 | 123.9 | 0.33x | FAIL (needs 6.07x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | h264_1080p10.mkv (1920x1080 10-bit, 180 frames) | 374.8 | 122.1 | 121.9 | 0.33x | FAIL (needs 6.14x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | h264_1080p8.mkv (1920x1080 8-bit, 180 frames) | 65.2 | 408.0 | 415.7 | 0.16x | FAIL (needs 12.52x more) | profile motion compensation, transforms, deblocking and CABAC |
| CPU-s / min (s) | h264_1080p8.mkv (1920x1080 8-bit, 180 frames) | 373.42 | 50.43 | 49.01 | 0.14x | FAIL (needs 14.81x more) | profile motion compensation, transforms, deblocking and CABAC |
| peak RSS (MiB) | h264_1080p8.mkv (1920x1080 8-bit, 180 frames) | 288.1 | 81.6 | 81.2 | 0.28x | FAIL (needs 7.06x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | h264_1080p8.mkv (1920x1080 8-bit, 180 frames) | 286.3 | 79.6 | 79.3 | 0.28x | FAIL (needs 7.20x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | h264_4k10.mkv (3840x2160 10-bit, 90 frames) | 17.3 | 134.3 | 121.9 | 0.13x | FAIL (needs 15.55x more) | profile motion compensation, transforms, deblocking and CABAC |
| CPU-s / min (s) | h264_4k10.mkv (3840x2160 10-bit, 90 frames) | 1527.58 | 178.76 | 189.18 | 0.12x | FAIL (needs 17.09x more) | profile motion compensation, transforms, deblocking and CABAC |
| peak RSS (MiB) | h264_4k10.mkv (3840x2160 10-bit, 90 frames) | 1671.5 | 451.3 | 451.0 | 0.27x | FAIL (needs 7.41x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | h264_4k10.mkv (3840x2160 10-bit, 90 frames) | 1669.7 | 449.3 | 449.0 | 0.27x | FAIL (needs 7.43x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | h264_4k8.mkv (3840x2160 8-bit, 90 frames) | 20.0 | 132.0 | 135.1 | 0.15x | FAIL (needs 13.19x more) | profile motion compensation, transforms, deblocking and CABAC |
| CPU-s / min (s) | h264_4k8.mkv (3840x2160 8-bit, 90 frames) | 1343.10 | 173.58 | 168.95 | 0.13x | FAIL (needs 15.48x more) | profile motion compensation, transforms, deblocking and CABAC |
| peak RSS (MiB) | h264_4k8.mkv (3840x2160 8-bit, 90 frames) | 1317.6 | 284.2 | 283.8 | 0.22x | FAIL (needs 9.27x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | h264_4k8.mkv (3840x2160 8-bit, 90 frames) | 1315.9 | 282.2 | 281.9 | 0.21x | FAIL (needs 9.33x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | hevc_1080p10.mkv (1920x1080 10-bit, 180 frames) | 52.9 | 201.0 | 201.6 | 0.26x | FAIL (needs 7.60x more) | profile motion compensation, transforms, deblocking and SAO |
| CPU-s / min (s) | hevc_1080p10.mkv (1920x1080 10-bit, 180 frames) | 385.67 | 90.57 | 90.07 | 0.23x | FAIL (needs 8.52x more) | profile motion compensation, transforms, deblocking and SAO |
| peak RSS (MiB) | hevc_1080p10.mkv (1920x1080 10-bit, 180 frames) | 285.0 | 158.4 | 158.3 | 0.56x | FAIL (needs 3.60x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | hevc_1080p10.mkv (1920x1080 10-bit, 180 frames) | 283.2 | 156.4 | 156.3 | 0.55x | FAIL (needs 3.62x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | hevc_1080p8.mkv (1920x1080 8-bit, 180 frames) | 41.8 | 247.2 | 247.0 | 0.17x | FAIL (needs 11.84x more) | profile motion compensation, transforms, deblocking and SAO |
| CPU-s / min (s) | hevc_1080p8.mkv (1920x1080 8-bit, 180 frames) | 505.96 | 69.72 | 69.30 | 0.14x | FAIL (needs 14.51x more) | profile motion compensation, transforms, deblocking and SAO |
| peak RSS (MiB) | hevc_1080p8.mkv (1920x1080 8-bit, 180 frames) | 259.5 | 111.3 | 111.3 | 0.43x | FAIL (needs 4.66x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | hevc_1080p8.mkv (1920x1080 8-bit, 180 frames) | 257.6 | 109.3 | 109.4 | 0.42x | FAIL (needs 4.71x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | hevc_4k10.mkv (3840x2160 10-bit, 90 frames) | 19.0 | 73.0 | 71.8 | 0.26x | FAIL (needs 7.69x more) | profile motion compensation, transforms, deblocking and SAO |
| CPU-s / min (s) | hevc_4k10.mkv (3840x2160 10-bit, 90 frames) | 1262.32 | 291.77 | 290.18 | 0.23x | FAIL (needs 8.65x more) | profile motion compensation, transforms, deblocking and SAO |
| peak RSS (MiB) | hevc_4k10.mkv (3840x2160 10-bit, 90 frames) | 1368.8 | 606.5 | 606.4 | 0.44x | FAIL (needs 4.51x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | hevc_4k10.mkv (3840x2160 10-bit, 90 frames) | 1366.8 | 604.5 | 604.4 | 0.44x | FAIL (needs 4.52x more) | measure retained packets, decoder buffers and pictures in flight |
| decode (fps) | hevc_4k8.mkv (3840x2160 8-bit, 90 frames) | 14.8 | 92.5 | 91.5 | 0.16x | FAIL (needs 12.47x more) | profile motion compensation, transforms, deblocking and SAO |
| CPU-s / min (s) | hevc_4k8.mkv (3840x2160 8-bit, 90 frames) | 1708.69 | 219.37 | 218.37 | 0.13x | FAIL (needs 15.58x more) | profile motion compensation, transforms, deblocking and SAO |
| peak RSS (MiB) | hevc_4k8.mkv (3840x2160 8-bit, 90 frames) | 1297.6 | 418.4 | 418.3 | 0.32x | FAIL (needs 6.20x more) | measure retained packets, decoder buffers and pictures in flight |
| peak PSS (MiB) | hevc_4k8.mkv (3840x2160 8-bit, 90 frames) | 1295.6 | 416.5 | 416.4 | 0.32x | FAIL (needs 6.22x more) | measure retained packets, decoder buffers and pictures in flight |
| open (ms) | av1_1080p10.mkv | 313.2 | 29.5 | 33.3 | 0.09x | FAIL (needs 21.21x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_1080p8.mkv | 290.9 | 27.5 | 25.6 | 0.09x | FAIL (needs 21.14x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_4k10.mkv | 892.5 | 77.1 | 79.0 | 0.09x | FAIL (needs 23.16x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_4k10.mp4 | 887.1 | 82.5 | 89.0 | 0.09x | FAIL (needs 21.51x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_4k8.mkv | 838.4 | 57.9 | 63.6 | 0.07x | FAIL (needs 28.97x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_opus.mkv | 61.6 | 6.7 | 6.7 | 0.11x | FAIL (needs 18.32x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | h264_1080p10.mkv | 226.1 | 77.0 | 109.2 | 0.34x | FAIL (needs 5.87x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | h264_1080p8.mkv | 248.8 | 52.1 | 80.2 | 0.21x | FAIL (needs 9.54x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | h264_1080p8.mp4 | 251.3 | 57.6 | 81.6 | 0.23x | FAIL (needs 8.73x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | h264_4k10.mkv | 732.2 | 235.3 | 304.3 | 0.32x | FAIL (needs 6.22x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | h264_4k8.mkv | 684.8 | 174.5 | 235.9 | 0.25x | FAIL (needs 7.85x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc10_eac3.mkv | 49.3 | 8.5 | 8.5 | 0.17x | FAIL (needs 11.62x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc_1080p10.mkv | 214.8 | 82.6 | 82.1 | 0.38x | FAIL (needs 5.20x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc_1080p8.mkv | 251.1 | 56.4 | 59.2 | 0.22x | FAIL (needs 8.91x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc_4k10.mkv | 586.4 | 253.4 | 265.3 | 0.43x | FAIL (needs 4.63x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc_4k10.mp4 | 598.5 | 254.6 | 259.9 | 0.43x | FAIL (needs 4.70x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc_4k8.mkv | 720.4 | 181.8 | 186.3 | 0.25x | FAIL (needs 7.93x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | jf_4k_av1_hdr10_40m.mp4 | 916.4 | 75.4 | 80.3 | 0.08x | FAIL (needs 24.32x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_4k10.mkv (80 ms RTT, 5 MB/s) | 1390 | 184.6 | 187.5 | 0.13x | FAIL (needs 15.06x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_4k10.mp4 (80 ms RTT, 5 MB/s) | 1296 | 375.6 | 377.5 | 0.29x | FAIL (needs 6.90x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | av1_opus.mkv (80 ms RTT, 5 MB/s) | 383.3 | 102.6 | 102.5 | 0.27x | FAIL (needs 7.47x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | h264_1080p8.mkv (80 ms RTT, 5 MB/s) | 759.9 | 162.1 | 174.0 | 0.21x | FAIL (needs 9.37x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | h264_1080p8.mp4 (80 ms RTT, 5 MB/s) | 665.6 | 349.2 | 359.3 | 0.52x | FAIL (needs 3.81x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc10_eac3.mkv (80 ms RTT, 5 MB/s) | 375.0 | 105.1 | 105.5 | 0.28x | FAIL (needs 7.13x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc_4k10.mkv (80 ms RTT, 5 MB/s) | 1119 | 381.5 | 370.9 | 0.34x | FAIL (needs 5.87x more) | measure time to first packet and time to first decoded picture separately |
| open (ms) | hevc_4k10.mp4 (80 ms RTT, 5 MB/s) | 1014 | 539.2 | 554.2 | 0.53x | FAIL (needs 3.76x more) | measure time to first packet and time to first decoded picture separately |
| seek (ms) | av1_1080p8.mkv → 25% | 2957 | 268.8 | 464.6 | 0.09x | FAIL (needs 22.00x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_1080p8.mkv → 25% | 17.00 | 2.00 | 61.00 | 0.12x | FAIL (needs 17.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | av1_1080p8.mkv → 50% | 4898 | 447.5 | 1329 | 0.09x | FAIL (needs 21.89x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_1080p8.mkv → 50% | 32.00 | 2.00 | 121.00 | 0.06x | FAIL (needs 32.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | av1_1080p8.mkv → 90% | 7352 | 680.4 | 1462 | 0.09x | FAIL (needs 21.61x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_1080p8.mkv → 90% | 56.00 | 2.00 | 217.00 | 0.04x | FAIL (needs 56.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | av1_4k10.mkv → 25% | 9042 | 615.8 | 1251 | 0.07x | FAIL (needs 29.37x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_4k10.mkv → 25% | 17.00 | 2.00 | 61.00 | 0.12x | FAIL (needs 17.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | av1_4k10.mkv → 50% | 15175 | 1012 | 2465 | 0.07x | FAIL (needs 29.98x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_4k10.mkv → 50% | 32.00 | 2.00 | 121.00 | 0.06x | FAIL (needs 32.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | av1_4k10.mkv → 90% | 24216 | 1636 | 4261 | 0.07x | FAIL (needs 29.60x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_4k10.mkv → 90% | 56.00 | 2.00 | 217.00 | 0.04x | FAIL (needs 56.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | av1_4k10.mp4 → 50% | 15853 | 1021 | 2486 | 0.06x | FAIL (needs 31.05x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_4k10.mp4 → 50% | 33.00 | 2.00 | 121.00 | 0.06x | FAIL (needs 33.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | h264_1080p8.mkv → 25% | 765.5 | 169.4 | 160.8 | 0.22x | FAIL (needs 9.04x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | h264_1080p8.mkv → 25% | 32.00 | 32.00 | 32.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | h264_1080p8.mkv → 50% | 1279 | 270.9 | 262.2 | 0.21x | FAIL (needs 9.44x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | h264_1080p8.mkv → 50% | 62.00 | 62.00 | 62.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | h264_1080p8.mkv → 90% | 2037 | 437.6 | 443.1 | 0.21x | FAIL (needs 9.31x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | h264_1080p8.mkv → 90% | 110.00 | 110.00 | 110.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | h264_1080p8.mp4 → 50% | 1688 | 283.0 | 274.5 | 0.17x | FAIL (needs 11.93x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | h264_1080p8.mp4 → 50% | 62.00 | 62.00 | 62.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | hevc_1080p8.mkv → 25% | 1012 | 373.5 | 399.6 | 0.37x | FAIL (needs 5.42x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | hevc_1080p8.mkv → 25% | 25.00 | 25.00 | 25.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | hevc_1080p8.mkv → 50% | 1731 | 643.9 | 628.3 | 0.37x | FAIL (needs 5.38x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | hevc_1080p8.mkv → 50% | 49.00 | 49.00 | 49.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | hevc_1080p8.mkv → 90% | 2892 | 1016 | 1010 | 0.35x | FAIL (needs 5.70x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | hevc_1080p8.mkv → 90% | 88.00 | 88.00 | 88.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | hevc_4k10.mkv → 25% | 2113 | 1164 | 1165 | 0.55x | FAIL (needs 3.63x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | hevc_4k10.mkv → 25% | 25.00 | 25.00 | 25.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | hevc_4k10.mkv → 50% | 3758 | 1998 | 2041 | 0.53x | FAIL (needs 3.76x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | hevc_4k10.mkv → 50% | 49.00 | 49.00 | 49.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | hevc_4k10.mkv → 90% | 5862 | 3260 | 3272 | 0.56x | FAIL (needs 3.60x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | hevc_4k10.mkv → 90% | 88.00 | 88.00 | 88.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | jf_4k_av1_hdr10_40m.mp4 → 13.7s | 13855 | 1812 | 3209 | 0.13x | FAIL (needs 15.29x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | jf_4k_av1_hdr10_40m.mp4 → 13.7s | 91.00 | 91.00 | 181.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | av1_4k10.mkv → 50% (80 ms RTT, 5 MB/s) | 15163 | 1301 | 2738 | 0.09x | FAIL (needs 23.32x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | av1_4k10.mkv → 50% (80 ms RTT, 5 MB/s) | 32.00 | 2.00 | 121.00 | 0.06x | FAIL (needs 32.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | h264_1080p8.mp4 → 50% (80 ms RTT, 5 MB/s) | 1700 | 866.5 | 545.4 | 0.51x | FAIL (needs 3.92x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | h264_1080p8.mp4 → 50% (80 ms RTT, 5 MB/s) | 62.00 | 62.00 | 62.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| seek (ms) | hevc_4k10.mkv → 50% (80 ms RTT, 5 MB/s) | 3724 | 2206 | 2232 | 0.59x | FAIL (needs 3.38x more) | compare preroll and decoder restart costs separately |
| seek frames out (frames) | hevc_4k10.mkv → 50% (80 ms RTT, 5 MB/s) | 49.00 | 49.00 | 49.00 | 1.00x | FAIL (needs 2.00x more) | compare preroll and decoder restart costs separately |
| size (stripped) (MiB) | android-arm64 | 16.1 | 8.9 | – | 0.55x | FAIL (needs 3.61x more) | compare linked decoder sets and shared libraries |
| size (stripped) (MiB) | android-arm64, app's Android set — PearTube without software AV1/HEVC (MediaCodec); FFmpeg keeps dav1d + hevc | 9.8 | 8.9 | – | 0.91x | FAIL (needs 2.21x more) | compare linked decoder sets and shared libraries |
| size (stripped) (MiB) | linux-x86_64 | 20.0 | 14.9 | 14.9 | 0.75x | FAIL (needs 2.68x more) | compare linked decoder sets and shared libraries |

| metric | rows | PASS | geomean advantage |
|---|---:|---:|---:|
| decode | 12 | 0 | 0.16x |
| CPU-s / min | 12 | 0 | 0.14x |
| peak RSS | 12 | 0 | 0.33x |
| peak PSS | 12 | 0 | 0.33x |
| open | 26 | 0 | 0.21x |
| seek | 21 | 0 | 0.19x |
| seek frames out | 21 | 0 | 0.35x |
| size (stripped) | 3 | 0 | 0.72x |

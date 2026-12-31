# Interoperability matrix

What librtmp2 and librtmp2-server are actually tested against, and what is not tested yet. Every row
carries an evidence link; a row without one does not belong here.

Status values:

| Status       | Meaning                                                               |
| ------------ | --------------------------------------------------------------------- |
| **CI**       | Automated in GitHub Actions on every push.                            |
| **Local**    | Script in `tests/interop/` that needs the peer binary on the machine. |
| **Manual**   | Documented run, no automation, no pinned version.                     |
| **Untested** | Nobody has reported it. Report yours - see the end of this page.      |

The peer version of a **CI** row is the one pinned in the workflow `env:` block or the one packaged
in the runner image. "CI" means that exact combination was driven end to end, not that every codec
profile or encoder setting works.

## Publisher -> librtmp2 (ingest)

| Publisher                                 | Version                                       | Transport   | Media                                             | Status                                              | Evidence                                                                                                                     |
| ----------------------------------------- | --------------------------------------------- | ----------- | ------------------------------------------------- | --------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------- |
| FFmpeg                                    | runner package (unpinned)                     | RTMP        | H.264 + AAC, keyframe large enough to span chunks | CI                                                  | [`ffmpeg_interop.sh`](../tests/interop/ffmpeg_interop.sh) in [`interop-ffmpeg.yml`](../.github/workflows/interop-ffmpeg.yml) |
| FFmpeg                                    | runner package (unpinned)                     | RTMP        | HEVC as Enhanced RTMP `hvc1`                      | CI, only when the runner ffmpeg has an HEVC encoder | [`enhanced_rtmp_interop.sh`](../tests/interop/enhanced_rtmp_interop.sh)                                                      |
| FFmpeg                                    | runner package (unpinned)                     | RTMP        | AV1 as Enhanced RTMP `av01`                       | CI, only when the runner ffmpeg has an AV1 encoder  | [`enhanced_rtmp_interop.sh`](../tests/interop/enhanced_rtmp_interop.sh)                                                      |
| OBS Studio                                | 29.1 or newer for HEVC/AV1 over Enhanced RTMP | RTMP, RTMPS | H.264/AAC, HEVC, AV1                              | Manual                                              | [OBS guide](https://openrtmp.org/guides/hevc-streaming-obs/); no version-pinned automated test                               |
| vMix, Wirecast, XSplit, hardware encoders | -                                             | -           | -                                                 | Untested                                            | -                                                                                                                            |

## librtmp2 client -> third-party server (publish)

| Server     | Version                                       | Transport | Media                                        | Status   | Evidence                                                                                                                   |
| ---------- | --------------------------------------------- | --------- | -------------------------------------------- | -------- | -------------------------------------------------------------------------------------------------------------------------- |
| MediaMTX   | v1.22.1, sha256-verified download             | RTMP      | H.264 + AAC, read back and decoded by ffmpeg | CI       | [`publish_interop.sh`](../tests/interop/publish_interop.sh) in [`interop-play.yml`](../.github/workflows/interop-play.yml) |
| nginx-rtmp | runner package `libnginx-mod-rtmp` (unpinned) | RTMP      | H.264 + AAC, read back and decoded by ffmpeg | CI       | [`publish_interop.sh`](../tests/interop/publish_interop.sh) in [`interop-play.yml`](../.github/workflows/interop-play.yml) |
| SRS        | -                                             | -         | -                                            | Untested | -                                                                                                                          |

## Player / pull

| Path                                | Version                   | Transport | Media       | Status                                           | Evidence                                                                                                             |
| ----------------------------------- | ------------------------- | --------- | ----------- | ------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------- |
| librtmp2 client pulls from MediaMTX | v1.22.1                   | RTMP      | H.264 + AAC | CI                                               | [`play_interop.sh`](../tests/interop/play_interop.sh) in [`interop-play.yml`](../.github/workflows/interop-play.yml) |
| FFmpeg plays from librtmp2-server   | runner package (unpinned) | RTMP      | H.264 + AAC | Untested in CI; covered by guide-level runs only | -                                                                                                                    |

## RTMPS

RTMPS publish and play are covered at the protocol level by
[`cross_platform_transport.rs`](../tests/cross_platform_transport.rs) (module `rtmps`): a real
`Server` and real `Client`s over TLS with a verified certificate, plus rejection of an untrusted
certificate.

Not covered: RTMPS from a real encoder (for example the OBS "RTMPS" output) or behind a
TLS-terminating proxy you do not control.

## How a row gets here

1. A run has evidence: a CI job, one of the scripts in `tests/interop/`, or a dated manual run that
   names client, client version, OS, transport, codecs and what was observed.
2. The evidence is linked in a pull request against this file.
3. A compatibility _problem_ is not a matrix row - open an
   [interoperability report](https://github.com/OpenRTMP/community/issues/new?template=interoperability_report.yml)
   with the failing path and logs. After it is fixed, the fixed case moves into the matrix; the
   report stays the record of the bug.

Rows in the **Untested** state are the useful ones for outside contributions: a single dated run of
OBS, vMix or a hardware encoder against `librtmp2-server` turns a "not tested" into a published
fact.

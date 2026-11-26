# syntax=docker/dockerfile:1

# The tool's pins: ffmpeg's build moves base bytes, so etherloom's worker image takes its tools, their pins and native/ from this file
# cargo xtask image builds the last stage, the tool itself; cargo xtask test-full builds the toolbox

FROM debian:trixie-slim AS tools
ARG TARGETARCH
RUN apt-get update \
  && apt-get install -y --no-install-recommends ca-certificates curl xz-utils \
  && rm -rf /var/lib/apt/lists/*
WORKDIR /tools

# GitHub drops HTTP/2 transfers of large assets mid-stream (curl 18)
ENV CURL_OPTS="-fsSL --http1.1 --retry 5 --retry-delay 3 --retry-all-errors"

# Month-end tag; BtbN prunes the daily ones
ARG FFMPEG_TAG=autobuild-2026-09-30-13-08
ARG FFMPEG_BUILD=ffmpeg-n8.1.3-9-g29e619e767
RUN set -eux; \
  case "$TARGETARCH" in \
    amd64) slug=linux64;    sha=dfa863a00ca81f1bdf58a372b18cff4820f0017e55de32778de8ecd8ed92a02e ;; \
    arm64) slug=linuxarm64; sha=8463881ca7a25015ca6e00f5c91dd2f1637eb73d33c8230413cb74db760a86b3 ;; \
    *) echo "unsupported TARGETARCH: $TARGETARCH" >&2; exit 1 ;; \
  esac; \
  file="${FFMPEG_BUILD}-${slug}-lgpl-8.1.tar.xz"; \
  curl $CURL_OPTS -o ffmpeg.tar.xz \
    "https://github.com/BtbN/FFmpeg-Builds/releases/download/${FFMPEG_TAG}/${file}"; \
  echo "${sha}  ffmpeg.tar.xz" | sha256sum -c -; \
  tar -xf ffmpeg.tar.xz; \
  mkdir -p /out/bin; \
  cp "${FFMPEG_BUILD}-${slug}-lgpl-8.1/bin/ffmpeg" "${FFMPEG_BUILD}-${slug}-lgpl-8.1/bin/ffprobe" /out/bin/

ARG FPCALC_VERSION=1.6.2
RUN set -eux; \
  case "$TARGETARCH" in \
    amd64) arch=x86_64; sha=c968ad4a0821592a79b158fb2e1f46cbe0a22a0a1dbc0743c67d68e75d15d2bb ;; \
    arm64) arch=arm64;  sha=3aa1498126ed272d805bc9d081c77965c9e1e1a0891bb112c13b56ef2ad47bad ;; \
    *) echo "unsupported TARGETARCH: $TARGETARCH" >&2; exit 1 ;; \
  esac; \
  curl $CURL_OPTS -o fpcalc.tar.gz \
    "https://github.com/acoustid/chromaprint/releases/download/v${FPCALC_VERSION}/chromaprint-fpcalc-${FPCALC_VERSION}-linux-${arch}.tar.gz"; \
  echo "${sha}  fpcalc.tar.gz" | sha256sum -c -; \
  tar -xf fpcalc.tar.gz; \
  cp "chromaprint-fpcalc-${FPCALC_VERSION}-linux-${arch}/fpcalc" /out/bin/

# Dated base; a rolling tag would change keydetect's bytes
FROM debian:trixie-20261005-slim AS keybuild
ARG LIBKEYFINDER_VERSION=2.2.8
RUN apt-get update \
  && apt-get install -y --no-install-recommends \
     build-essential cmake libfftw3-dev ca-certificates git \
  && rm -rf /var/lib/apt/lists/*
# cmake leaves it unoptimized without flags; -ffp-contract=off and -fno-builtin keep its chromagram bit-identical to that build at an eighth of the CPU
RUN git clone --depth 1 --branch "${LIBKEYFINDER_VERSION}" \
     https://github.com/mixxxdj/libkeyfinder.git /tmp/libkeyfinder \
  && cmake -DCMAKE_INSTALL_PREFIX=/usr/local -DBUILD_TESTING=OFF \
     -DCMAKE_CXX_FLAGS="-O2 -ffp-contract=off -fno-builtin" \
     -S /tmp/libkeyfinder -B /tmp/libkeyfinder/build \
  && cmake --build /tmp/libkeyfinder/build --parallel "$(nproc)" \
  && cmake --install /tmp/libkeyfinder/build
COPY native/keydetect.cpp /build/keydetect.cpp
RUN g++ -std=c++11 -O2 \
     -DKEYDETECT_VERSION="\"libkeyfinder ${LIBKEYFINDER_VERSION}\"" \
     /build/keydetect.cpp -o /usr/local/bin/keydetect -lkeyfinder -lfftw3

# BPM: Queen Mary's tempo tracker (GPLv2, a separate executable), at the commit qm-vamp-plugins 1.8.0 pins
FROM debian:trixie-20261005-slim AS qmbuild
ARG QM_DSP_COMMIT=4d2a4a4e0c2dd0ddf07bf9d2a224ded912712714
RUN apt-get update \
  && apt-get install -y --no-install-recommends build-essential ca-certificates git \
  && rm -rf /var/lib/apt/lists/*
RUN git clone https://github.com/c4dm/qm-dsp.git /tmp/qm-dsp \
  && git -C /tmp/qm-dsp checkout "${QM_DSP_COMMIT}"
COPY native/qm-beats.cpp /build/qm-beats.cpp
RUN cd /tmp/qm-dsp \
  && gcc -O2 -c -Iext/kissfft -Iext/kissfft/tools -Dkiss_fft_scalar=double \
     ext/kissfft/kiss_fft.c ext/kissfft/tools/kiss_fftr.c \
  && g++ -std=c++11 -O2 -I. -Iext/kissfft -Iext/kissfft/tools -Dkiss_fft_scalar=double \
     -DQM_BEATS_VERSION="\"qm-dsp ${QM_DSP_COMMIT} TempoTrackV2\"" \
     /build/qm-beats.cpp dsp/onsets/DetectionFunction.cpp dsp/phasevocoder/PhaseVocoder.cpp \
     dsp/transforms/FFT.cpp dsp/tempotracking/TempoTrackV2.cpp maths/MathUtilities.cpp \
     kiss_fft.o kiss_fftr.o -o /usr/local/bin/qm-beats

# The image production runs, since keydetect links its Debian libraries
FROM node:24.22.2-trixie-slim AS runtime
COPY --from=tools /out/bin/ /usr/local/bin/
COPY --from=keybuild /usr/local/bin/keydetect /usr/local/bin/keydetect
COPY --from=qmbuild /usr/local/bin/qm-beats /usr/local/bin/qm-beats
COPY --from=keybuild /usr/local/lib/libkeyfinder.so* /usr/local/lib/
RUN apt-get update \
  && apt-get install -y --no-install-recommends libfftw3-double3 \
  && rm -rf /var/lib/apt/lists/* \
  && ldconfig

FROM runtime AS toolbox
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
RUN apt-get update \
  && apt-get install -y --no-install-recommends ca-certificates gcc libc6-dev rustup \
  && rm -rf /var/lib/apt/lists/*
COPY rust-toolchain.toml /toolchain/rust-toolchain.toml
RUN set -eux; \
  channel="$(sed -n 's/^channel = "\(.*\)"/\1/p' /toolchain/rust-toolchain.toml)"; \
  components="$(sed -n 's/^components = \[\(.*\)\]/\1/p' /toolchain/rust-toolchain.toml | tr -d '" ')"; \
  test -n "$channel"; \
  rustup set profile minimal; \
  rustup toolchain install "$channel" --component "$components"; \
  rustup default "$channel"

WORKDIR /work

FROM toolbox AS build
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY .cargo .cargo
COPY src src
COPY fixture-gen fixture-gen
COPY xtask xtask
RUN --mount=type=cache,target=/usr/local/cargo/registry \
  --mount=type=cache,target=/work/target \
  cargo build --release --locked --package athanor --bin athanor \
  && cp target/release/athanor /usr/local/bin/athanor

FROM runtime AS image
COPY --from=build /usr/local/bin/athanor /usr/local/bin/athanor
ENTRYPOINT ["athanor"]

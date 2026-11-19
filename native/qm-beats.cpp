// qm-beats: beat times through qm-dsp's TempoTrackV2, one per line in seconds
// Usage: qm-beats <mono 16-bit 44.1 kHz WAV>; mirrors qm-vamp-plugins' BeatTrack "new" method at its defaults, which Mixxx also drives
// Streams the data chunk a step at a time, so only the detection function grows with duration
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <vector>

#include "dsp/onsets/DetectionFunction.h"
#include "dsp/tempotracking/TempoTrackV2.h"

#ifndef QM_BEATS_VERSION
#define QM_BEATS_VERSION "qm-dsp unknown"
#endif

namespace {

uint32_t readLe32(const uint8_t* bytes) {
  return static_cast<uint32_t>(bytes[0]) | (static_cast<uint32_t>(bytes[1]) << 8) |
         (static_cast<uint32_t>(bytes[2]) << 16) | (static_cast<uint32_t>(bytes[3]) << 24);
}

uint16_t readLe16(const uint8_t* bytes) {
  return static_cast<uint16_t>(bytes[0]) | (static_cast<uint16_t>(bytes[1]) << 8);
}

// Leaves the file at the first sample of the data chunk
bool readWavHeader(std::FILE* file, unsigned& channels, unsigned& rate, unsigned& bits) {
  uint8_t riff[12];
  if (std::fread(riff, 1, sizeof(riff), file) != sizeof(riff) || std::memcmp(riff, "RIFF", 4) != 0 ||
      std::memcmp(riff + 8, "WAVE", 4) != 0) {
    return false;
  }
  uint8_t header[8];
  while (std::fread(header, 1, sizeof(header), file) == sizeof(header)) {
    const uint32_t size = readLe32(header + 4);
    if (std::memcmp(header, "data", 4) == 0) return true;
    const long padded = static_cast<long>(size) + static_cast<long>(size & 1u);
    if (std::memcmp(header, "fmt ", 4) == 0 && size >= 16) {
      uint8_t body[16];
      if (std::fread(body, 1, sizeof(body), file) != sizeof(body)) return false;
      channels = readLe16(body + 2);
      rate = readLe32(body + 4);
      bits = readLe16(body + 14);
      if (std::fseek(file, padded - 16, SEEK_CUR) != 0) return false;
      continue;
    }
    if (std::fseek(file, padded, SEEK_CUR) != 0) return false;
  }
  return false;
}

}  // namespace

int main(int argc, char** argv) {
  if (argc == 2 && std::strcmp(argv[1], "--version") == 0) {
    std::printf("%s\n", QM_BEATS_VERSION);
    return 0;
  }
  if (argc != 2) {
    std::fprintf(stderr, "usage: %s <file.wav>\n", argv[0]);
    return 2;
  }
  std::FILE* file = std::fopen(argv[1], "rb");
  unsigned channels = 0, rate = 0, bits = 0;
  if (file == nullptr || !readWavHeader(file, channels, rate, bits) || channels != 1 || bits != 16 ||
      rate == 0) {
    std::fprintf(stderr, "qm-beats: need a mono 16-bit PCM WAV\n");
    return 2;
  }

  const int step = int(rate * 0.01161 + 0.0001);
  const int frame = step * 2;
  DFConfig config;
  config.DFType = DF_COMPLEXSD;
  config.stepSize = step;
  config.frameLength = frame;
  config.dbRise = 3;
  config.adaptiveWhitening = false;
  config.whiteningRelaxCoeff = -1;
  config.whiteningFloor = -1;
  DetectionFunction detection(config);

  // A frame spans two steps, so each new step slides the window by half
  std::vector<double> window(frame, 0.0);
  std::vector<int16_t> chunk(step);
  std::vector<double> output;
  bool primed = false;
  size_t read;
  while ((read = std::fread(chunk.data(), 2, step, file)) > 0) {
    std::memmove(window.data(), window.data() + step, sizeof(double) * step);
    for (int index = 0; index < step; ++index) {
      window[step + index] = index < int(read) ? chunk[index] / 32768.0 : 0.0;
    }
    if (!primed) {
      primed = true;
      continue;
    }
    output.push_back(detection.processTimeDomain(window.data()));
  }
  std::fclose(file);
  std::memmove(window.data(), window.data() + step, sizeof(double) * step);
  std::fill(window.begin() + step, window.end(), 0.0);
  output.push_back(detection.processTimeDomain(window.data()));

  size_t nonZero = output.size();
  while (nonZero > 0 && output[nonZero - 1] <= 0.0) --nonZero;
  std::vector<double> df;
  std::vector<double> beatPeriod;
  for (size_t index = 2; index < nonZero; ++index) {
    df.push_back(output[index]);
    beatPeriod.push_back(0.0);
  }
  if (df.empty()) return 0;

  TempoTrackV2 tracker(rate, step);
  std::vector<double> tempi;
  tracker.calculateBeatPeriod(df, beatPeriod, tempi, 120.0, false);
  std::vector<double> beats;
  tracker.calculateBeats(df, beatPeriod, beats, 0.9, 4.0);
  for (double beat : beats) {
    std::printf("%.6f\n", (beat + 2) * step / double(rate));
  }
  return 0;
}

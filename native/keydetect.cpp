// keydetect: musical-key detection over a 16-bit PCM WAV through libkeyfinder
// Usage: keydetect <file.wav>; prints {"tonic":"A","mode":"minor"}, or nothing for silence or empty audio
// Exits non-zero only on a read or parse fault, which the leaf degrades to a null key
// Streams the data chunk through libkeyfinder's progressive chromagram, so memory stays flat however long the source
#include <keyfinder/keyfinder.h>

#include <cstdint>
#include <cstdio>
#include <cstring>
#include <exception>
#include <vector>

namespace {

// Ten seconds of 44.1 kHz mono per pass; the chromagram, not the chunk, is what grows with duration
const size_t chunkFrames = 441000;

uint32_t readLe32(const uint8_t* bytes) {
  return static_cast<uint32_t>(bytes[0]) |
         (static_cast<uint32_t>(bytes[1]) << 8) |
         (static_cast<uint32_t>(bytes[2]) << 16) |
         (static_cast<uint32_t>(bytes[3]) << 24);
}

uint16_t readLe16(const uint8_t* bytes) {
  return static_cast<uint16_t>(bytes[0]) |
         (static_cast<uint16_t>(bytes[1]) << 8);
}

struct WavFormat {
  unsigned int bitsPerSample = 0;
  unsigned int channels = 0;
  unsigned int frameRate = 0;
  // The declared data size, which a streamed WAV fills with a placeholder
  uint32_t dataSize = 0;
};

// Leaves the file positioned at the first sample of the data chunk
bool readWavHeader(std::FILE* file, WavFormat& format) {
  uint8_t riff[12];
  if (std::fread(riff, 1, sizeof(riff), file) != sizeof(riff) ||
      std::memcmp(riff, "RIFF", 4) != 0 ||
      std::memcmp(riff + 8, "WAVE", 4) != 0) {
    return false;
  }
  uint8_t header[8];
  while (std::fread(header, 1, sizeof(header), file) == sizeof(header)) {
    const uint32_t size = readLe32(header + 4);
    if (std::memcmp(header, "data", 4) == 0) {
      format.dataSize = size;
      return true;
    }
    // RIFF chunks are word-aligned, so an odd size carries one pad byte
    const long padded = static_cast<long>(size) + static_cast<long>(size & 1u);
    if (std::memcmp(header, "fmt ", 4) == 0 && size >= 16) {
      uint8_t body[16];
      if (std::fread(body, 1, sizeof(body), file) != sizeof(body)) return false;
      format.channels = readLe16(body + 2);
      format.frameRate = readLe32(body + 4);
      format.bitsPerSample = readLe16(body + 14);
      if (std::fseek(file, padded - 16, SEEK_CUR) != 0) return false;
      continue;
    }
    if (std::fseek(file, padded, SEEK_CUR) != 0) return false;
  }
  return false;
}

}  // namespace

// Baked at compile time from the pinned libkeyfinder tag in the worker Dockerfile, as the detector's provenance
#ifndef KEYDETECT_VERSION
#define KEYDETECT_VERSION "libkeyfinder unknown"
#endif

int main(int argc, char** argv) {
  if (argc == 2 && std::strcmp(argv[1], "--version") == 0) {
    std::printf("%s\n", KEYDETECT_VERSION);
    return 0;
  }
  if (argc != 2) {
    std::fprintf(stderr, "usage: %s <file.wav>\n", argv[0]);
    return 2;
  }
  std::FILE* file = std::fopen(argv[1], "rb");
  if (file == nullptr) {
    std::fprintf(stderr, "keydetect: cannot open %s\n", argv[1]);
    return 2;
  }
  WavFormat format;
  if (!readWavHeader(file, format)) {
    std::fclose(file);
    std::fprintf(stderr, "keydetect: not a WAVE file\n");
    return 2;
  }
  if (format.channels == 0 || format.frameRate == 0 ||
      format.bitsPerSample != 16) {
    std::fclose(file);
    std::fprintf(stderr, "keydetect: unsupported WAV (need 16-bit PCM)\n");
    return 2;
  }

  KeyFinder::key_t key = KeyFinder::SILENCE;
  size_t totalSamples = 0;
  try {
    static KeyFinder::KeyFinder keyFinder;
    KeyFinder::Workspace workspace;
    std::vector<int16_t> samples(chunkFrames * format.channels);
    // Reading stops at the declared size or the end of the file, whichever comes first
    size_t remaining = format.dataSize / 2;
    while (remaining > 0) {
      const size_t wanted = remaining < samples.size() ? remaining : samples.size();
      // A truncated file's trailing partial frame is dropped rather than split
      const size_t read = std::fread(samples.data(), 2, wanted, file);
      const size_t frames = read / format.channels;
      if (frames == 0) break;
      remaining -= read;
      KeyFinder::AudioData audio;
      audio.setFrameRate(format.frameRate);
      audio.setChannels(format.channels);
      audio.addToSampleCount(static_cast<unsigned int>(frames * format.channels));
      // libkeyfinder works on relative spectral content, so raw int16 values need no normalization
      for (size_t index = 0; index < frames * format.channels; ++index) {
        audio.setSample(static_cast<unsigned int>(index),
                        static_cast<double>(samples[index]));
      }
      keyFinder.progressiveChromagram(audio, workspace);
      totalSamples += frames * format.channels;
    }
    std::fclose(file);
    // Empty audio reads as no key
    if (totalSamples == 0) return 0;
    keyFinder.finalChromagram(workspace);
    key = keyFinder.keyOfChromagram(workspace);
  } catch (const std::exception& error) {
    std::fprintf(stderr, "keydetect: %s\n", error.what());
    return 2;
  }
  if (key == KeyFinder::SILENCE) return 0;

  // key_t walks (major, minor) pairs up in semitones from A, so value / 2 is the tonic and value % 2 the mode
  // Sharps match the stored closed vocabulary (core keyTonic)
  static const char* const tonics[] = {"A",  "A#", "B", "C",  "C#", "D",
                                       "D#", "E",  "F", "F#", "G",  "G#"};
  std::printf("{\"tonic\":\"%s\",\"mode\":\"%s\"}\n",
              tonics[static_cast<int>(key) / 2],
              (static_cast<int>(key) % 2 == 0) ? "major" : "minor");
  return 0;
}

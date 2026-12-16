#pragma once

#include <cstddef>
#include <cstdint>

#define PROT_READ 0x1
#define PROT_WRITE 0x2
#define MAP_PRIVATE 0x02
#define MAP_ANONYMOUS 0x20
#define MAP_ANON MAP_ANONYMOUS
#define MAP_NORESERVE 0x4000
#define MAP_FAILED (reinterpret_cast<void *>(-1))

extern "C" {
__declspec(dllimport) void *__stdcall VirtualAlloc(
    void *lpAddress, size_t dwSize, uint32_t flAllocationType, uint32_t flProtect);
__declspec(dllimport) int __stdcall VirtualFree(
    void *lpAddress, size_t dwSize, uint32_t dwFreeType);
}

inline void *mmap(void *addr, size_t length, int /*prot*/, int /*flags*/, int /*fd*/,
                  int64_t /*offset*/) {
  constexpr uint32_t kMemCommit = 0x1000;
  constexpr uint32_t kMemReserve = 0x2000;
  constexpr uint32_t kPageReadWrite = 0x04;
  void *ptr = VirtualAlloc(addr, length, kMemCommit | kMemReserve, kPageReadWrite);
  return ptr ? ptr : MAP_FAILED;
}

inline int munmap(void *addr, size_t /*length*/) {
  constexpr uint32_t kMemRelease = 0x8000;
  return VirtualFree(addr, 0, kMemRelease) ? 0 : -1;
}

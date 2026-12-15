#ifndef NEO_RV32_MMIO_H
#define NEO_RV32_MMIO_H

#include <stdint.h>

#define RAM_BASE          0x00000000u
#define RAM_SIZE          0x02000000u /* 32 MiB */
#define HEAP_LIMIT        0x01F00000u /* 1 MiB reserved for stack at top of RAM */
#define STACK_TOP         0x01FFFFF0u

#define WAD_ROM_BASE      0x10000000u
#define WAD_ROM_MAX_SIZE  0x02000000u /* 32 MiB */

#define MMIO_FB_PRESENT   (*(volatile uint32_t *)0x20000000u)
#define MMIO_PALETTE_ADDR (*(volatile uint32_t *)0x20000004u)
#define MMIO_TIMER_MS     (*(volatile uint32_t *)0x20000008u)
#define MMIO_KEY_EVENT    (*(volatile uint32_t *)0x2000000Cu)
#define MMIO_UART_TX      (*(volatile uint32_t *)0x20000010u)
#define MMIO_WAD_SIZE     (*(volatile uint32_t *)0x20000014u)
#define MMIO_FB_WIDTH     (*(volatile uint32_t *)0x20000018u)
#define MMIO_FB_HEIGHT    (*(volatile uint32_t *)0x2000001Cu)

#define KEY_EVENT_VALID   0x80000000u
#define KEY_EVENT_PRESSED 0x00000100u
#define KEY_EVENT_KEYMASK 0x000000FFu

#endif /* NEO_RV32_MMIO_H */

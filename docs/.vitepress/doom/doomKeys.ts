/**
 * DoomGeneric keycode constants verified against `doomkeys.h`.
 *
 * Maps browser `KeyboardEvent.code` values to Doom's internal key numbers.
 */

export const DOOM_KEYS = {
  RIGHTARROW: 0xae,
  LEFTARROW: 0xac,
  UPARROW: 0xad,
  DOWNARROW: 0xaf,
  STRAFE_L: 0xa0,
  STRAFE_R: 0xa1,
  USE: 0xa2,
  FIRE: 0xa3,
  ESCAPE: 27,
  ENTER: 13,
  TAB: 9,
  F1: 0x80 + 0x3b, // 0xbb
  F2: 0x80 + 0x3c, // 0xbc
  F3: 0x80 + 0x3d, // 0xbd
  F4: 0x80 + 0x3e, // 0xbe
  F5: 0x80 + 0x3f, // 0xbf
  F6: 0x80 + 0x40, // 0xc0
  F7: 0x80 + 0x41, // 0xc1
  F8: 0x80 + 0x42, // 0xc2
  F9: 0x80 + 0x43, // 0xc3
  F10: 0x80 + 0x44, // 0xc4
  F11: 0x80 + 0x57, // 0xd7
  F12: 0x80 + 0x58, // 0xd8
  BACKSPACE: 0x7f,
  PAUSE: 0xff,
  EQUALS: 0x3d,
  MINUS: 0x2d,
  RSHIFT: 0x80 + 0x36, // 0xb6
  RCTRL: 0x80 + 0x1d, // 0x9d
  RALT: 0x80 + 0x38, // 0xb8
} as const

export const CODE_TO_DOOM_KEY: Readonly<Record<string, number>> = {
  // Movement & turning
  ArrowUp: DOOM_KEYS.UPARROW,
  KeyW: DOOM_KEYS.UPARROW,
  ArrowDown: DOOM_KEYS.DOWNARROW,
  KeyS: DOOM_KEYS.DOWNARROW,
  ArrowLeft: DOOM_KEYS.LEFTARROW,
  ArrowRight: DOOM_KEYS.RIGHTARROW,
  KeyA: DOOM_KEYS.STRAFE_L,
  KeyD: DOOM_KEYS.STRAFE_R,

  // Actions
  KeyE: DOOM_KEYS.USE,
  Space: DOOM_KEYS.USE,
  ControlLeft: DOOM_KEYS.FIRE,
  ControlRight: DOOM_KEYS.FIRE,
  KeyF: DOOM_KEYS.FIRE,
  KeyJ: DOOM_KEYS.FIRE,
  ShiftLeft: DOOM_KEYS.RSHIFT,
  ShiftRight: DOOM_KEYS.RSHIFT,
  AltLeft: DOOM_KEYS.RALT,
  AltRight: DOOM_KEYS.RALT,

  // Menus, automap & screen size
  Enter: DOOM_KEYS.ENTER,
  NumpadEnter: DOOM_KEYS.ENTER,
  Escape: DOOM_KEYS.ESCAPE,
  Tab: DOOM_KEYS.TAB,
  Backspace: DOOM_KEYS.BACKSPACE,
  Pause: DOOM_KEYS.PAUSE,
  Equal: DOOM_KEYS.EQUALS,
  NumpadAdd: DOOM_KEYS.EQUALS,
  Minus: DOOM_KEYS.MINUS,
  NumpadSubtract: DOOM_KEYS.MINUS,

  // Confirmation prompts
  KeyY: 121, // 'y'
  KeyN: 110, // 'n'

  // Weapon selection
  Digit1: 49, // '1'
  Digit2: 50, // '2'
  Digit3: 51, // '3'
  Digit4: 52, // '4'
  Digit5: 53, // '5'
  Digit6: 54, // '6'
  Digit7: 55, // '7'

  // Function keys (help, save/load, detail toggle F5, gamma F11, etc.)
  F1: DOOM_KEYS.F1,
  F2: DOOM_KEYS.F2,
  F3: DOOM_KEYS.F3,
  F4: DOOM_KEYS.F4,
  F5: DOOM_KEYS.F5,
  F6: DOOM_KEYS.F6,
  F7: DOOM_KEYS.F7,
  F8: DOOM_KEYS.F8,
  F9: DOOM_KEYS.F9,
  F10: DOOM_KEYS.F10,
  F11: DOOM_KEYS.F11,
  F12: DOOM_KEYS.F12,
}

/**
 * Keys whose browser default behavior (scrolling, tab focus change, quick-find)
 * should be suppressed while a Doom viewport has keyboard focus.
 */
export const PREVENT_DEFAULT_CODES: ReadonlySet<string> = new Set([
  'ArrowUp',
  'ArrowDown',
  'ArrowLeft',
  'ArrowRight',
  'Space',
  'Tab',
  'Backspace',
  'AltLeft',
  'AltRight',
  'F1',
  'F3',
  'F5',
  'F6',
  'F7',
  'F10',
])

export const ALT_ALLOWED_CODES: ReadonlySet<string> = new Set([
  'AltLeft',
  'AltRight',
  'ArrowUp',
  'ArrowDown',
  'ArrowLeft',
  'ArrowRight',
  'ShiftLeft',
  'ShiftRight',
  'ControlLeft',
  'ControlRight',
  'Space',
])

export function mapKeyboardCodeToDoomKey(code: string): number | null {
  const mapped = CODE_TO_DOOM_KEY[code]
  return mapped === undefined ? null : mapped
}

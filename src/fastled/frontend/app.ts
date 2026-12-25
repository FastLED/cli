/**
 * FastLED/cli unified React + strict TypeScript frontend entry point (#305, #5729).
 */

import { Terminal } from './vendor/xterm/build/xterm.js';
import { FitAddon } from './vendor/xterm/build/addon-fit.js';
import { mountFastLEDApp } from './src/ui/mount.tsx';

const g = globalThis as unknown as Record<string, unknown>;
g.__fastled_cli_host = true;
g.__fastled_create_xterm = () => {
  const terminal = new Terminal({ scrollback: 5000, fontSize: 14, cursorBlink: true });
  const fitAddon = new FitAddon();
  terminal.loadAddon(fitAddon);
  return { terminal, fit: () => fitAddon.fit() };
};

mountFastLEDApp();

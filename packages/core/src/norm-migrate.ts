// One-time moves for people upgrading from norm to Norman (issue 97).
//
// - Norman's own folders: `~/.config/norm`, `~/.local/share/norm`, the cache
//   and state dirs become `.../norman`. Done at startup by `global.ts`, before
//   anything reads them, and only when the `norman` folder doesn't exist yet.
//   A move leaves the marker file below in the data folder.
// - A project's `.opencode/` becomes `.norman/`, and `opencode.json(c)` (in the
//   project or inside that folder, or in the global config folder) becomes
//   `norman.json(c)`. Only for someone who upgraded from norm (the marker
//   exists): Norman reads only the new names, so without the move their
//   project config would stop loading. Someone who never ran norm keeps their
//   `.opencode/` for opencode. When a project already has `.norman/`, its
//   `.opencode/` is left alone and not read.
//
// Synchronous on purpose: it runs at import (`global.ts`) and before config
// is read, and touches a handful of paths.

import fs from "fs"
import os from "os"
import path from "path"

export const LEGACY_APP = "norm"
export const APP = "norman"
export const LEGACY_CONFIG_DIR = ".opencode"
export const CONFIG_DIR = ".norman"
export const LEGACY_CONFIG_NAME = "opencode"
export const CONFIG_NAME = "norman"
/** In the data folder; its presence means "this person upgraded from norm". */
export const MARKER = "upgraded-from-norm"

function exists(p: string) {
  try {
    fs.lstatSync(p)
    return true
  } catch {
    return false
  }
}

function isDir(p: string) {
  try {
    return fs.statSync(p).isDirectory()
  } catch {
    return false
  }
}

function note(dataDir: string, line: string) {
  try {
    fs.mkdirSync(dataDir, { recursive: true })
    fs.appendFileSync(path.join(dataDir, MARKER), `${new Date().toISOString()} ${line}\n`)
  } catch {}
}

function move(from: string, to: string) {
  if (!exists(from) || exists(to)) return false
  try {
    fs.renameSync(from, to)
    return true
  } catch {
    return false
  }
}

/** `opencode.json(c)` → `norman.json(c)` in one folder. */
export function renameConfigFiles(dir: string, dataDir: string) {
  for (const ext of [".json", ".jsonc"]) {
    const from = path.join(dir, LEGACY_CONFIG_NAME + ext)
    const to = path.join(dir, CONFIG_NAME + ext)
    if (move(from, to)) note(dataDir, `moved ${from} to ${to}`)
  }
}

/**
 * Moves norm's XDG folders to Norman's. `pairs` maps each legacy folder to its
 * new one. Returns whether this person upgraded from norm (now or earlier).
 */
export function global(input: { pairs: [string, string][]; dataDir: string; configDir: string }) {
  for (const [from, to] of input.pairs) {
    if (!isDir(from)) continue
    if (move(from, to)) note(input.dataDir, `moved ${from} to ${to}`)
  }
  const upgraded = exists(path.join(input.dataDir, MARKER))
  if (upgraded) renameConfigFiles(input.configDir, input.dataDir)
  return upgraded
}

const done = new Set<string>()

/**
 * Moves `.opencode/` and `opencode.json(c)` to Norman's names in `directory`
 * and each folder above it up to `worktree` (the folders config is read from),
 * once per process. Never the home folder: `~/.opencode` is a stock opencode
 * install, not project config.
 */
export function project(input: { directory: string; worktree?: string; dataDir: string; home?: string }) {
  if (!exists(path.join(input.dataDir, MARKER))) return
  const key = `${input.directory}\0${input.worktree ?? ""}`
  if (done.has(key)) return
  done.add(key)
  const home = path.resolve(input.home ?? os.homedir())
  const stop = input.worktree ? path.resolve(input.worktree) : undefined
  let dir = path.resolve(input.directory)
  while (true) {
    if (dir !== home) {
      const legacy = path.join(dir, LEGACY_CONFIG_DIR)
      const next = path.join(dir, CONFIG_DIR)
      if (isDir(legacy) && move(legacy, next)) note(input.dataDir, `moved ${legacy} to ${next}`)
      if (isDir(next)) renameConfigFiles(next, input.dataDir)
      renameConfigFiles(dir, input.dataDir)
    }
    if (stop && dir === stop) break
    const parent = path.dirname(dir)
    if (parent === dir) break
    dir = parent
  }
}

export * as NormMigrate from "./norm-migrate"

import { describe, expect, test } from "bun:test"
import fs from "fs"
import os from "os"
import path from "path"
import { NormEnv } from "../src/norm-env"
import { NormMigrate } from "../src/norm-migrate"

describe("NormEnv.alias", () => {
  test("NORMAN_ names set OPENCODE_ ones, and win over them", () => {
    const env: Record<string, string | undefined> = {
      NORMAN_CONFIG: "/norman.json",
      OPENCODE_CONFIG: "/opencode.json",
      NORMAN_DISABLE_LSP_DOWNLOAD: "1",
      OPENCODE_SERVER_PASSWORD: "kept",
    }
    NormEnv.alias(env)
    expect(env.OPENCODE_CONFIG).toBe("/norman.json")
    expect(env.OPENCODE_DISABLE_LSP_DOWNLOAD).toBe("1")
    expect(env.OPENCODE_SERVER_PASSWORD).toBe("kept")
  })

  test("Norman's own variables are not copied to OPENCODE_", () => {
    const env: Record<string, string | undefined> = { NORMAN_HOME: "/sandbox", NORMAN_DISABLE: "1" }
    NormEnv.alias(env)
    expect(env.OPENCODE_HOME).toBeUndefined()
    expect(env.OPENCODE_DISABLE).toBeUndefined()
  })

  test("an old NORM_ name still works, and a NORMAN_ one wins over it", () => {
    const env: Record<string, string | undefined> = { NORM_HOME: "/old", NORM_DEBUG: "1", NORMAN_DEBUG: "0" }
    NormEnv.alias(env)
    expect(env.NORMAN_HOME).toBe("/old")
    expect(env.NORMAN_DEBUG).toBe("0")
  })

  test("runs once, so a child keeps what its parent set", () => {
    const env: Record<string, string | undefined> = { NORMAN_CONFIG: "/a" }
    NormEnv.alias(env)
    env.OPENCODE_CONFIG = "/set-for-child"
    NormEnv.alias(env)
    expect(env.OPENCODE_CONFIG).toBe("/set-for-child")
  })
})

function tmp() {
  return fs.mkdtempSync(path.join(os.tmpdir(), "norman-migrate-"))
}

describe("NormMigrate", () => {
  test("moves norm's folders to norman's and marks the upgrade", () => {
    const root = tmp()
    const oldData = path.join(root, "share/norm")
    const oldConfig = path.join(root, "config/norm")
    fs.mkdirSync(oldData, { recursive: true })
    fs.mkdirSync(oldConfig, { recursive: true })
    fs.writeFileSync(path.join(oldData, "auth.json"), "{}")
    fs.writeFileSync(path.join(oldConfig, "opencode.jsonc"), "{}")
    const data = path.join(root, "share/norman")
    const config = path.join(root, "config/norman")
    const upgraded = NormMigrate.global({
      pairs: [
        [oldData, data],
        [oldConfig, config],
      ],
      dataDir: data,
      configDir: config,
    })
    expect(upgraded).toBe(true)
    expect(fs.existsSync(path.join(data, "auth.json"))).toBe(true)
    expect(fs.existsSync(path.join(data, NormMigrate.MARKER))).toBe(true)
    expect(fs.existsSync(path.join(config, "norman.jsonc"))).toBe(true)
    expect(fs.existsSync(oldData)).toBe(false)
  })

  test("a fresh install moves nothing and is not an upgrade", () => {
    const root = tmp()
    const data = path.join(root, "share/norman")
    const config = path.join(root, "config/norman")
    fs.mkdirSync(config, { recursive: true })
    fs.writeFileSync(path.join(config, "opencode.json"), "{}")
    expect(NormMigrate.global({ pairs: [[path.join(root, "share/norm"), data]], dataDir: data, configDir: config })).toBe(false)
    expect(fs.existsSync(path.join(config, "opencode.json"))).toBe(true)
  })

  test("an existing norman folder is never replaced", () => {
    const root = tmp()
    const oldData = path.join(root, "norm")
    const data = path.join(root, "norman")
    fs.mkdirSync(oldData)
    fs.mkdirSync(data)
    fs.writeFileSync(path.join(data, "auth.json"), "new")
    NormMigrate.global({ pairs: [[oldData, data]], dataDir: data, configDir: path.join(root, "c") })
    expect(fs.readFileSync(path.join(data, "auth.json"), "utf8")).toBe("new")
    expect(fs.existsSync(oldData)).toBe(true)
  })

  test("a project's .opencode becomes .norman only after an upgrade from norm", () => {
    const root = tmp()
    const data = path.join(root, "data")
    const project = path.join(root, "repo")
    const sub = path.join(project, "pkg")
    fs.mkdirSync(path.join(project, ".opencode"), { recursive: true })
    fs.mkdirSync(sub, { recursive: true })
    fs.writeFileSync(path.join(project, ".opencode", "opencode.json"), "{}")
    fs.writeFileSync(path.join(project, "opencode.jsonc"), "{}")

    NormMigrate.project({ directory: sub, worktree: project, dataDir: data, home: root })
    expect(fs.existsSync(path.join(project, ".opencode"))).toBe(true)

    fs.mkdirSync(data, { recursive: true })
    fs.writeFileSync(path.join(data, NormMigrate.MARKER), "")
    NormMigrate.project({ directory: sub, worktree: project, dataDir: data, home: root })
    expect(fs.existsSync(path.join(project, ".opencode"))).toBe(false)
    expect(fs.existsSync(path.join(project, ".norman", "norman.json"))).toBe(true)
    expect(fs.existsSync(path.join(project, "norman.jsonc"))).toBe(true)
  })

  test("a project with both folders keeps both, and the home folder is never touched", () => {
    const home = tmp()
    const data = path.join(home, "data")
    fs.mkdirSync(data)
    fs.writeFileSync(path.join(data, NormMigrate.MARKER), "")
    fs.mkdirSync(path.join(home, ".opencode"))
    const project = path.join(home, "both")
    fs.mkdirSync(path.join(project, ".opencode"), { recursive: true })
    fs.mkdirSync(path.join(project, ".norman"))
    NormMigrate.project({ directory: project, dataDir: data, home })
    expect(fs.existsSync(path.join(project, ".opencode"))).toBe(true)
    expect(fs.existsSync(path.join(home, ".opencode"))).toBe(true)
    expect(fs.existsSync(path.join(home, ".norman"))).toBe(false)
  })
})

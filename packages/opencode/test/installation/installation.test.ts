import { describe, expect, test } from "bun:test"
import { makeGlobalNode } from "@opencode-ai/core/effect/app-node"
import { LayerNode } from "@opencode-ai/core/effect/layer-node"
import { httpClient } from "@opencode-ai/core/effect/app-node-platform"
import { Effect, Exit, Fiber, Layer, Stream } from "effect"
import * as TestClock from "effect/testing/TestClock"
import { HttpClient, HttpClientRequest, HttpClientResponse } from "effect/unstable/http"
import { ChildProcess, ChildProcessSpawner } from "effect/unstable/process"
import { Installation } from "../../src/installation"
import { InstallationVersion } from "@opencode-ai/core/installation/version"
import { CrossSpawnSpawner } from "@opencode-ai/core/cross-spawn-spawner"
import { testEffect } from "../lib/effect"

const encoder = new TextEncoder()

// A handler that returns undefined never responds.
function mockHttpClient(handler: (request: HttpClientRequest.HttpClientRequest) => Response | undefined) {
  const client = HttpClient.make((request) => {
    const response = handler(request)
    return response ? Effect.succeed(HttpClientResponse.fromWeb(request, response)) : Effect.never
  })
  return Layer.succeed(HttpClient.HttpClient, client)
}

function mockSpawner(
  handler: (cmd: string, args: readonly string[]) => string | { code: number; stdout?: string; stderr?: string } = () =>
    "",
) {
  const spawner = ChildProcessSpawner.make((command) => {
    const std = ChildProcess.isStandardCommand(command) ? command : undefined
    const result = handler(std?.command ?? "", std?.args ?? [])
    const output = typeof result === "string" ? { code: 0, stdout: result, stderr: "" } : result
    return Effect.succeed(
      ChildProcessSpawner.makeHandle({
        pid: ChildProcessSpawner.ProcessId(0),
        exitCode: Effect.succeed(ChildProcessSpawner.ExitCode(output.code)),
        isRunning: Effect.succeed(false),
        kill: () => Effect.void,
        stdin: { [Symbol.for("effect/Sink/TypeId")]: Symbol.for("effect/Sink/TypeId") } as any,
        stdout: output.stdout ? Stream.make(encoder.encode(output.stdout)) : Stream.empty,
        stderr: output.stderr ? Stream.make(encoder.encode(output.stderr)) : Stream.empty,
        all: Stream.empty,
        getInputFd: () => ({ [Symbol.for("effect/Sink/TypeId")]: Symbol.for("effect/Sink/TypeId") }) as any,
        getOutputFd: () => Stream.empty,
        unref: Effect.succeed(Effect.void),
      }),
    )
  })
  return Layer.succeed(ChildProcessSpawner.ChildProcessSpawner, spawner)
}

function jsonResponse(body: unknown) {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { "content-type": "application/json" },
  })
}

function testLayer(
  httpHandler: (request: HttpClientRequest.HttpClientRequest) => Response | undefined,
  spawnHandler?: (cmd: string, args: readonly string[]) => string | { code: number; stdout?: string; stderr?: string },
) {
  const spawnerNode = makeGlobalNode({
    service: ChildProcessSpawner.ChildProcessSpawner,
    layer: mockSpawner(spawnHandler),
    deps: [],
  })
  return LayerNode.compile(Installation.node, [
    [httpClient, mockHttpClient(httpHandler)],
    [CrossSpawnSpawner.node, spawnerNode],
  ])
}

describe("installation", () => {
  describe("isUpdate", () => {
    test("only counts newer releases in the installed major version", () => {
      expect(Installation.isUpdate("1.19.0", "1.19.1")).toBe(true)
      expect(Installation.isUpdate("1.19.0", "1.20.0")).toBe(true)
      expect(Installation.isUpdate("1.19.0", "1.19.0")).toBe(false)
      expect(Installation.isUpdate("1.19.0", "1.18.35")).toBe(false)
      expect(Installation.isUpdate("1.19.0", "2.0.0")).toBe(false)
      expect(Installation.isUpdate("1.9.0", "1.10.0")).toBe(true)
    })

    test("compares preview builds within their channel", () => {
      expect(Installation.isUpdate("0.0.0-dev-202610110139", "0.0.0-dev-202610120000")).toBe(true)
      expect(Installation.isUpdate("0.0.0-dev-202610120000", "0.0.0-dev-202610110139")).toBe(false)
    })

    test("source builds only accept OpenCode 1 releases", () => {
      expect(Installation.isUpdate("local", "1.19.0")).toBe(true)
      expect(Installation.isUpdate("local", "2.0.0")).toBe(false)
      expect(Installation.isUpdate("1.19.0", "not-a-version")).toBe(false)
    })
  })

  // norm: version checks read the fork's own releases (fathom-x/norm), never
  // npm or Homebrew, and skip owallet-v* releases that share the repo.
  describe("latest", () => {
    const atom = (...tags: string[]) =>
      new Response(
        `<feed>${tags.map((t) => `<link href="https://github.com/fathom-x/norm/releases/tag/${t}"/>`).join("")}</feed>`,
        { status: 200 },
      )

    for (const method of ["curl", "npm", "brew", "unknown"] as const) {
      const urls: string[] = []
      testEffect(
        testLayer((request) => {
          urls.push(request.url)
          return atom("owallet-v0.9.0", "v0.1.30", "v0.1.29")
        }),
      ).effect(`reads the newest norm tag from the releases feed for ${method}`, () =>
        Effect.gen(function* () {
          expect(yield* Installation.use.latest(method)).toBe("0.1.30")
          expect(urls).toEqual(["https://github.com/fathom-x/norm/releases.atom"])
        }),
      )
    }

    testEffect(
      testLayer((request) => {
        if (request.url.endsWith("releases.atom")) return new Response("not found", { status: 404 })
        return jsonResponse([{ tag_name: "owallet-v0.9.0" }, { tag_name: "v0.1.31" }, { tag_name: "v0.1.30" }])
      }),
    ).effect("falls back to the releases API, skipping owallet releases", () =>
      Effect.gen(function* () {
        expect(yield* Installation.use.latest("curl")).toBe("0.1.31")
      }),
    )

    testEffect(
      testLayer((request) => {
        if (request.url.endsWith("releases.atom")) return atom("owallet-v0.9.0")
        return jsonResponse([{ tag_name: "owallet-v0.9.0" }])
      }),
    ).effect("fails when the repo has no norm release", () =>
      Effect.gen(function* () {
        expect(Exit.isFailure(yield* Installation.use.latest("curl").pipe(Effect.exit))).toBe(true)
      }),
    )
  })

  describe("upgrade", () => {
    testEffect(
      testLayer(
        () => new Response("install script with token=secret", { status: 200 }),
        (cmd, args) => {
          if (cmd === "bash" && args[0] === "--version") return "GNU bash"
          if (cmd === "bash" || cmd === "sh") return { code: 1, stderr: "script output with token=secret" }
          return ""
        },
      ),
    ).effect("returns sanitized typed errors when the curl install script fails", () =>
      Effect.gen(function* () {
        const error = yield* Effect.flip(Installation.use.upgrade("curl", "1.99.9"))
        expect(error).toBeInstanceOf(Installation.UpgradeFailedError)
        expect(error.stderr).toBe("Upgrade failed for curl (exit code 1).")
        expect(error.message).toBe(error.stderr)
        expect(error.stderr).not.toContain("secret")
        expect(error.stderr).not.toContain("script output")
      }),
    )

    testEffect(
      testLayer(
        () => new Response("install script", { status: 200 }),
        (cmd, args) => {
          if (cmd === "bash" && args[0] === "--version") return { code: 1, stderr: "missing" }
          if (cmd === "bash") return { code: 1, stderr: "should not execute installer with bash" }
          if (cmd === "sh") return "ok"
          return ""
        },
      ),
    ).effect("falls back to sh when bash is unavailable during curl upgrade", () =>
      Effect.gen(function* () {
        yield* Installation.use.upgrade("curl", "1.99.9")
      }),
    )
  })

  // norm: only the installer can upgrade norm. Package managers would install
  // upstream opencode-ai, and the "major" upgrade would install OpenCode 2.
  describe("upgrade per method", () => {
    const spawned: string[] = []
    const fetched: string[] = []
    const layer = testLayer(
      (request) => {
        fetched.push(request.url)
        return new Response("install script", { status: 200 })
      },
      (cmd, args) => {
        spawned.push([cmd, ...args].join(" "))
        return ""
      },
    )

    testEffect(layer).effect("refuses every package manager without running anything", () =>
      Effect.gen(function* () {
        for (const method of ["npm", "yarn", "pnpm", "bun", "brew", "scoop", "choco"] as const) {
          const error = yield* Effect.flip(Installation.use.upgrade(method, "0.1.99"))
          expect(error).toBeInstanceOf(Installation.UpgradeFailedError)
          expect(error.stderr).toContain(`norm is not distributed through ${method}`)
          expect(error.stderr).toContain("fathom-x/norm/main/install")
        }
        expect(spawned).toEqual([])
        expect(fetched).toEqual([])
      }),
    )

    testEffect(layer).effect("upgrades curl installs with norm's own installer", () =>
      Effect.gen(function* () {
        yield* Installation.use.upgrade("curl", "0.1.99")
        expect(fetched).toEqual(["https://raw.githubusercontent.com/fathom-x/norm/main/install"])
      }),
    )
  })

  describe("upgradeMajor", () => {
    const spawned: string[] = []
    const fetched: string[] = []
    testEffect(
      testLayer(
        (request) => {
          fetched.push(request.url)
          return new Response("", { status: 200 })
        },
        (cmd, args) => {
          spawned.push([cmd, ...args].join(" "))
          return ""
        },
      ),
    ).effect("never installs OpenCode 2", () =>
      Effect.gen(function* () {
        for (const method of ["curl", "npm", "pnpm", "bun", "yarn", "brew", "choco", "scoop"] as const) {
          const error = yield* Effect.flip(Installation.use.upgradeMajor(method))
          expect(error.stderr).toContain("norm has no major upgrade")
        }
        expect(spawned).toEqual([])
        expect(fetched).toEqual([])
      }),
    )
  })
})

import { LayerNode } from "@opencode-ai/core/effect/layer-node"
import { AppNodeBuilder } from "@opencode-ai/core/effect/app-node-builder"
import { httpClient } from "@opencode-ai/core/effect/app-node-platform"
import { Effect, Layer, Schema, Context, Stream } from "effect"
import { serviceUse } from "@opencode-ai/core/effect/service-use"
import { HttpClient, HttpClientRequest, HttpClientResponse } from "effect/unstable/http"
import { withTransientReadRetry } from "@/util/effect-http-client"
import { errorMessage } from "@/util/error"
import { ChildProcess } from "effect/unstable/process"
import { AppProcess } from "@opencode-ai/core/process"
import path from "path"
import { makeRuntime } from "@opencode-ai/core/effect/runtime"
import semver from "semver"
import { InstallationChannel, InstallationVersion } from "@opencode-ai/core/installation/version"
import { InstallationEvent } from "@opencode-ai/schema/installation-event"

export type Method = "curl" | "npm" | "yarn" | "pnpm" | "bun" | "brew" | "scoop" | "choco" | "unknown"

// norm's releases live in a (currently private) GitHub repo; a token in the
// environment lets the update check and self-upgrade reach it.
function normReleaseAuthHeaders(): Record<string, string> {
  const token = process.env["GITHUB_TOKEN"] ?? process.env["GH_TOKEN"]
  return token ? { Authorization: `Bearer ${token}` } : {}
}

export type ReleaseType = "patch" | "minor" | "major"

export const Event = InstallationEvent

export const Info = Schema.Struct({
  version: Schema.String,
  latest: Schema.String,
}).annotate({ identifier: "InstallationInfo" })
export type Info = Schema.Schema.Type<typeof Info>

export function userAgent(client = "cli") {
  return `opencode/${InstallationChannel}/${InstallationVersion}/${client}`
}

export const USER_AGENT = userAgent()

export function isLocal() {
  return InstallationChannel === "local"
}

export class UpgradeFailedError extends Schema.TaggedErrorClass<UpgradeFailedError>()("UpgradeFailedError", {
  stderr: Schema.String,
}) {
  override get message() {
    return this.stderr
  }
}

// OpenCode 1 only updates within its own major version. OpenCode 2 is offered separately through
// upgradeMajor, so package sources that already publish 2.x (such as Homebrew Core) must not be
// reported as a normal update.
export function isUpdate(current: string, latest: string) {
  if (!semver.valid(latest)) return false
  if (!semver.valid(current)) return semver.major(latest) === 1
  return semver.major(latest) === semver.major(current) && semver.gt(latest, current)
}

// Response schemas for external version APIs
const GitHubRelease = Schema.Struct({ tag_name: Schema.String })
const GitHubReleaseList = Schema.Array(GitHubRelease)

export interface Interface {
  readonly info: () => Effect.Effect<Info>
  readonly method: () => Effect.Effect<Method>
  readonly latest: (method?: Method) => Effect.Effect<string>
  readonly upgrade: (method: Method, target: string) => Effect.Effect<void, UpgradeFailedError>
  readonly upgradeMajor: (method: Method) => Effect.Effect<void, UpgradeFailedError>
}

export const MAJOR_INSTRUCTIONS = "https://opencode.ai/v2/docs"

export class Service extends Context.Service<Service, Interface>()("@opencode/Installation") {}

export const use = serviceUse(Service)

const layer: Layer.Layer<Service, never, HttpClient.HttpClient | AppProcess.Service> = Layer.effect(
  Service,
  Effect.gen(function* () {
    const http = yield* HttpClient.HttpClient
    const httpOk = HttpClient.filterStatusOk(withTransientReadRetry(http))
    const appProcess = yield* AppProcess.Service

    const text = Effect.fnUntraced(
      function* (cmd: string[], opts?: { cwd?: string; env?: Record<string, string> }) {
        const result = yield* appProcess.run(
          ChildProcess.make(cmd[0], cmd.slice(1), {
            cwd: opts?.cwd,
            env: opts?.env,
            extendEnv: true,
          }),
        )
        return result.stdout.toString("utf8")
      },
      Effect.catch(() => Effect.succeed("")),
    )

    const run = Effect.fnUntraced(
      function* (cmd: string[], opts?: { cwd?: string; env?: Record<string, string> }) {
        const result = yield* appProcess.run(
          ChildProcess.make(cmd[0], cmd.slice(1), {
            cwd: opts?.cwd,
            env: opts?.env,
            extendEnv: true,
          }),
        )
        return {
          code: result.exitCode,
          stdout: result.stdout.toString("utf8"),
          stderr: result.stderr.toString("utf8"),
        }
      },
      Effect.catch((err) => Effect.succeed({ code: 1, stdout: "", stderr: errorMessage(err) })),
    )

    const upgradeFailure = (method: Method, result?: { code: number; stdout: string; stderr: string }) => {
      if (method === "choco") return "not running from an elevated command shell"
      if (result) return `Upgrade failed for ${method} (exit code ${result.code}).`
      return `Upgrade failed for ${method}.`
    }

    const upgradeScriptShell = Effect.fnUntraced(function* () {
      const bashVersion = yield* text(["bash", "--version"])
      if (bashVersion) return "bash"
      return "sh"
    })

    const upgradeCurl = Effect.fnUntraced(
      function* (target: string) {
        // norm: self-upgrade re-runs the fork's own installer, which honors
        // GITHUB_TOKEN (inherited via extendEnv below) for private-repo
        // release downloads.
        const response = yield* httpOk.execute(
          HttpClientRequest.get("https://raw.githubusercontent.com/fathom-x/norm/main/install").pipe(
            HttpClientRequest.setHeaders(normReleaseAuthHeaders()),
          ),
        )
        const body = yield* response.text
        const bodyBytes = new TextEncoder().encode(body)
        const shell = yield* upgradeScriptShell()
        const result = yield* appProcess.run(
          ChildProcess.make(shell, [], {
            stdin: Stream.make(bodyBytes),
            env: { VERSION: target },
            extendEnv: true,
          }),
        )
        return {
          code: result.exitCode,
          stdout: result.stdout.toString("utf8"),
          stderr: result.stderr.toString("utf8"),
        }
      },
      Effect.mapError(() => new UpgradeFailedError({ stderr: upgradeFailure("curl") })),
    )

    const result: Interface = {
      info: Effect.fn("Installation.info")(function* () {
        return {
          version: InstallationVersion,
          latest: yield* result.latest(),
        }
      }),
      method: Effect.fn("Installation.method")(function* () {
        if (process.execPath.includes(path.join(".norm", "bin"))) return "curl" as Method
        // A NORM_HOME sandbox is a curl install too — the installer put the
        // binary in <NORM_HOME>/bin, and inherits NORM_HOME on the way back
        // out, so `upgrade` replaces the sandbox's copy and nothing else.
        if (process.env["NORM_HOME"] && process.execPath.startsWith(path.resolve(process.env["NORM_HOME"])))
          return "curl" as Method
        if (process.execPath.includes(path.join(".opencode", "bin"))) return "curl" as Method
        if (process.execPath.includes(path.join(".local", "bin"))) return "curl" as Method
        // norm: upstream probed npm/brew/scoop/choco here for an
        // `opencode`/`opencode-ai` install. norm is distributed only by the
        // `install` script, so those probes cannot identify a norm install —
        // they identify a *stock opencode* install, and on a machine running
        // both (the side-by-side case norm is designed for) the upgrade would
        // then target opencode. Anything not recognised above is "unknown",
        // and `upgrade` tells the user to re-run the installer.
        return "unknown" as Method
      }),
      // Reports the installed version when there's no OpenCode 1 update this install method can deliver,
      // so callers offer OpenCode 2 through the major upgrade instead.
      latest: Effect.fn("Installation.latest")(function* (_method?: Method) {
        // norm: every method checks the fork's own releases. upstream asked
        // npm/Homebrew/Chocolatey/Scoop here, which report *stock opencode's*
        // version; norm is only distributed by its installer (see method()).
        // norm: version-check against the fork's own releases, not upstream
        // opencode's. `releases/latest` is unusable here: owallet-v* releases
        // share this repo, and whichever release published most recently wins
        // "latest" — so read newest-first and take the newest bare v* tag.
        // Prefer the releases.atom feed: it is served by github.com's web
        // tier, not the REST API, so it doesn't consume the anonymous
        // per-IP API quota (60/h — easily exhausted on a shared coworking
        // or CI egress IP, and this very check used to contribute to that).
        const atom = yield* httpOk
          .execute(HttpClientRequest.get("https://github.com/fathom-x/norm/releases.atom"))
          .pipe(
            Effect.flatMap((feed) => feed.text),
            Effect.orElseSucceed(() => ""),
          )
        const atomTag = atom.match(/\/releases\/tag\/(v\d[^"'<&]*)/)?.[1]
        if (atomTag) return atomTag.replace(/^v/, "")

        // Fallback: the REST API, which honors GITHUB_TOKEN — the atom feed
        // 404s anonymously while the repo is private, and web-tier auth
        // doesn't take a token. An anonymous API request against a private
        // repo 404s too; the caller treats the failure as "no update info".
        const response = yield* httpOk.execute(
          HttpClientRequest.get("https://api.github.com/repos/fathom-x/norm/releases?per_page=30").pipe(
            HttpClientRequest.acceptJson,
            HttpClientRequest.setHeaders(normReleaseAuthHeaders()),
          ),
        )
        const data = yield* HttpClientResponse.schemaBodyJson(GitHubReleaseList)(response)
        const tag = data.find((release) => /^v\d/.test(release.tag_name))?.tag_name
        if (!tag) return yield* Effect.die(new Error("no norm release found in fathom-x/norm"))
        return tag.replace(/^v/, "")
      }, Effect.orDie),
      upgrade: Effect.fn("Installation.upgrade")(function* (m: Method, target: string) {
        // norm: no "2.x is OpenCode 2" refusal — norm versions are its own.
        let upgradeResult: { code: number; stdout: string; stderr: string } | undefined
        switch (m) {
          case "curl":
            upgradeResult = yield* upgradeCurl(target)
            break
          // norm publishes no package-manager artifacts; these would install
          // upstream `opencode-ai`, replacing norm with a different product.
          case "npm":
          case "yarn":
          case "pnpm":
          case "bun":
          case "brew":
          case "scoop":
          case "choco":
            return yield* new UpgradeFailedError({
              stderr:
                `norm is not distributed through ${m}. Re-run the installer to upgrade:\n` +
                `  curl -fsSL https://raw.githubusercontent.com/fathom-x/norm/main/install | bash`,
            })
          default:
            return yield* new UpgradeFailedError({ stderr: `Unknown installation method: ${m}` })
        }
        if (!upgradeResult || upgradeResult.code !== 0) {
          return yield* new UpgradeFailedError({ stderr: upgradeFailure(m, upgradeResult) })
        }
        yield* Effect.logInfo("upgraded", {
          method: m,
          target,
          stdout: upgradeResult.stdout,
          stderr: upgradeResult.stderr,
        })
        yield* text([process.execPath, "--version"])
      }),
      // norm: upstream's "major" upgrade installs stock OpenCode 2 over this
      // binary. norm has no such upgrade; every norm release comes from
      // `latest`/`upgrade` above.
      upgradeMajor: Effect.fn("Installation.upgradeMajor")(function* (_m: Method) {
        return yield* new UpgradeFailedError({
          stderr: "norm has no major upgrade (OpenCode 2 is a different product). Run `norm upgrade` for the latest norm.",
        })
      }),
    }

    return Service.of(result)
  }),
)

export const node = LayerNode.make({ service: Service, layer: layer, deps: [httpClient, AppProcess.node] })

const { runPromise } = makeRuntime(Service, AppNodeBuilder.build(node))

export const latest = (...args: Parameters<Interface["latest"]>) => runPromise((s) => s.latest(...args))
export const method = () => runPromise((s) => s.method())
export const upgrade = (...args: Parameters<Interface["upgrade"]>) => runPromise((s) => s.upgrade(...args))
export const upgradeMajor = (...args: Parameters<Interface["upgradeMajor"]>) =>
  runPromise((s) => s.upgradeMajor(...args))

export * as Installation from "."

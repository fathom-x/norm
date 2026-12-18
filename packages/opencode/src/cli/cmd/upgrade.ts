import type { Argv } from "yargs"
import { UI } from "../ui"
import * as prompts from "@clack/prompts"
import { Installation } from "../../installation"
import { InstallationVersion } from "@opencode-ai/core/installation/version"

export const UpgradeCommand = {
  command: "upgrade [target]",
  // norm: `update` is the same command — half of muscle memory types one,
  // half the other (yargs aliases share the builder and handler).
  aliases: ["update"],
  describe: "upgrade norm to the latest or a specific version",
  builder: (yargs: Argv) => {
    return yargs
      .positional("target", {
        describe: "version to upgrade to, for ex '0.1.48' or 'v0.1.48'",
        type: "string",
      })
      .option("method", {
        alias: "m",
        describe: "installation method to use",
        type: "string",
        choices: ["curl", "npm", "pnpm", "bun", "brew", "choco", "scoop"],
      })
  },
  handler: async (args: { target?: string; method?: string }) => {
    UI.empty()
    UI.println(UI.logo("  "))
    UI.empty()
    prompts.intro("Upgrade")
    const detectedMethod = await Installation.method()
    const method = (args.method as Installation.Method) ?? detectedMethod
    if (method === "unknown") {
      prompts.log.error(`opencode is installed to ${process.execPath} and may be managed by a package manager`)
      const install = await prompts.select({
        message: "Install anyways?",
        options: [
          { label: "Yes", value: true },
          { label: "No", value: false },
        ],
        initialValue: false,
      })
      if (!install) {
        prompts.outro("Done")
        return
      }
    }
    prompts.log.info("Using method: " + method)

    // norm: no `--major` (upstream's move to OpenCode 2, which would replace
    // norm with a stock opencode). norm updates only from its own releases.
    const target = args.target
      ? args.target.replace(/^v/, "")
      : await Installation.latest(method).catch(() => undefined)
    if (!target) {
      prompts.log.error("Couldn't check for updates")
      prompts.outro("Done")
      return
    }

    // norm: the curl method's installer also manages the bundled owallet, so
    // "norm is already current" is not a no-op there — the installer skips
    // the norm binary itself but still refreshes owallet from the newest
    // owallet-v* release. Only the package-manager methods (which have no
    // owallet step) can safely skip the whole run.
    const normCurrent = InstallationVersion === target
    if (normCurrent && method !== "curl") {
      prompts.log.warn(`norm upgrade skipped: ${target} is already installed`)
      prompts.outro("Done")
      return
    }

    if (normCurrent) {
      prompts.log.info(`norm ${target} is already installed — checking owallet`)
    } else {
      prompts.log.info(`From ${InstallationVersion} → ${target}`)
    }
    const spinner = prompts.spinner()
    spinner.start(normCurrent ? "Updating owallet..." : "Upgrading...")
    const err = await Installation.upgrade(method, target).catch((err) => err)
    if (err) {
      spinner.stop("Upgrade failed", 1)
      if (err instanceof Installation.UpgradeFailedError) {
        // necessary because choco only allows install/upgrade in elevated terminals
        if (method === "choco" && err.stderr.includes("not running from an elevated command shell")) {
          prompts.log.error("Please run the terminal as Administrator and try again")
        } else {
          prompts.log.error(err.stderr)
        }
      } else if (err instanceof Error) prompts.log.error(err.message)
      prompts.outro("Done")
      return
    }
    spinner.stop(normCurrent ? "owallet check complete" : "Upgrade complete")
    prompts.outro("Done")
  },
}

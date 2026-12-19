// Norman's environment variable names (issue 97).
//
// Norman is an opencode fork, so its code reads upstream's ~130
// `OPENCODE_*` variables. Users set them as `NORMAN_*` too: for every
// `NORMAN_<X>` this copies the value to `OPENCODE_<X>`, so the code needs no
// change and an opencode sync that adds a variable gets a `NORMAN_` name for
// free. When both are set the `NORMAN_` name wins. The `OPENCODE_` names keep
// working, so someone who runs both opencode and Norman changes nothing.
//
// Norman's own variables were `NORM_*` before the rename and are `NORMAN_*`
// now (`NORMAN_HOME`, `NORMAN_DISABLE`, ...). An old `NORM_<X>` still works:
// it is copied to `NORMAN_<X>` when that is unset. Those are never mirrored to
// `OPENCODE_*` (upstream has no such variables).
//
// Runs once per process, at import. It is imported first by the CLI entry
// point and by `global.ts` and `flag/flag.ts`, which read the environment at
// import. A child Norman inherits the copied values, so `NORMAN_ENV_ALIASED`
// stops it from undoing an `OPENCODE_*` value its parent set for it.

/** Norman's own variables (the part after `NORMAN_`). Not upstream's. */
export const OWN = new Set([
  "HOME",
  "DISABLE",
  "DISABLE_WAKE",
  "DEBUG",
  "OWALLET_URL",
  "OWALLET_ENV",
  "OWALLET_IDLE_TIMEOUT",
  "OWALLET_LOOPBACK_LOGIN",
  "KEYCHAIN",
  "OVERPAY_URL",
  "OVERPAY_URL_ENABLED",
  "BUILD_TARGETS",
  "ENV_ALIASED",
])

export function alias(env: Record<string, string | undefined> = process.env) {
  if (env["NORMAN_ENV_ALIASED"]) return
  for (const key of Object.keys(env)) {
    if (!key.startsWith("NORM_")) continue
    const name = "NORMAN_" + key.slice("NORM_".length)
    if (env[name] === undefined) env[name] = env[key]
  }
  for (const key of Object.keys(env)) {
    if (!key.startsWith("NORMAN_")) continue
    const rest = key.slice("NORMAN_".length)
    if (!rest || OWN.has(rest)) continue
    env["OPENCODE_" + rest] = env[key]
  }
  env["NORMAN_ENV_ALIASED"] = "1"
}

alias()

export * as NormEnv from "./norm-env"

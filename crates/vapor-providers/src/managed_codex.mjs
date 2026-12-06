// Embedded in the provider adapter. The Diocles installation owns account configuration,
// qualification, authentication, quota and process custody. Never read native auth files.
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { existsSync, realpathSync, statSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [op, home, key, vapor, ...args] = process.argv.slice(1);
const denied = (reason) => {
  throw Object.assign(new Error(reason), { reason });
};
const reasons = new Set([
  "unavailable",
  "other_machine",
  "qualification_expired",
  "needs_reconciliation",
  "busy",
  "quota_limited",
  "reserve_held",
  "ready",
]);
const report = (value) => process.stdout.write(JSON.stringify(value));
const sha = (s) => typeof s === "string" && /^[a-f0-9]{64}$/.test(s);
function trusted(entry) {
  const path = realpathSync(entry),
    meta = statSync(path);
  if (
    !meta.isFile() ||
    meta.mode & 0o022 ||
    ![process.getuid(), 0].includes(meta.uid)
  )
    denied("unavailable");
  return path;
}
const bindingFields = [
  "id", "profileKey", "accountKey", "lockDir", "home", "sqliteHome", "controlHome",
  "controlSqliteHome", "cwd", "executable", "version",
];
const sameBinding = (a, b) => bindingFields.every((field) => a[field] === b[field]);
const noop = () => {};
async function run() {
  const bin = [
    join(home, ".local/bin/oh"),
    join(home, ".local/bin/diocles"),
    "/opt/homebrew/bin/oh",
    "/opt/homebrew/bin/diocles",
    "/usr/local/bin/oh",
    "/usr/local/bin/diocles",
    "/usr/bin/oh",
    "/usr/bin/diocles",
  ].find(existsSync);
  if (!bin) denied("unavailable");
  const root = join(dirname(dirname(trusted(bin))), "src");
  const module = (name) =>
    import(pathToFileURL(trusted(join(root, name + ".mjs"))));
  // Diocles chooses the current OH authority, including on hosts that still
  // retain a separate legacy copy. Pin its choice across this admission.
  const manager = await module("config");
  const configPath = manager.configPath();
  if (![join(home, ".config/oh/config.json"), join(home, ".config/diocles/config.json")].includes(configPath))
    denied("unavailable");
  const load = () => {
    if (manager.configPath() !== configPath) denied("unavailable");
    return manager.loadConfig(configPath);
  };
  const cfg = await load();
  if (
    cfg.localCodex?.enabled !== true ||
    cfg.device?.id !== cfg.localCodex.authorityDeviceId
  ) {
    if (op === "inventory") return report([]);
    denied("unavailable");
  }
  const [profiles, policy, capacity, sessions, files] = await Promise.all(
    [
      "codex-profiles",
      "account-policy",
      "local-codex-capacity",
      "managed-sessions",
      "files",
    ].map(module),
  );
  const getPool = () =>
    capacity.localCodexCapacity(cfg, Date.now(), { refresh: false });
  let pool = await getPool();
  async function inspect(p) {
    const homes = profiles.codexProfileHomes(cfg, p.id);
    const profileKey = basename(dirname(homes.work.home));
    if (!sha(profileKey)) denied("unavailable");
    let qualification,
      reason = "unavailable";
    if (!policy.accountAllowedHere(cfg, "codex", p.id))
      reason = "other_machine";
    else
      try {
        qualification = await profiles.inspectCodexProfileQualification({
          config: cfg,
          id: p.id,
        });
        const row = pool?.accounts?.find((a) => a.id === p.id);
        if (qualification.custody === "needs_reconciliation")
          reason = "needs_reconciliation";
        else if (qualification.busy) reason = "busy";
        else if (!qualification.qualified) reason = "qualification_expired";
        else if (row?.quotaLimited || row?.state === "cooldown")
          reason = "quota_limited";
        else if (pool?.holdBack) reason = "reserve_held";
        else if (row?.usable === true && qualification.custody === "available")
          reason = "ready";
      } catch {
        /* malformed, retired or unbound work folder stays unavailable */
      }
    return {
      profile_key: profileKey,
      label: p.email,
      ready: reason === "ready",
      reason,
      identity: qualification?.accountKey || null,
    };
  }
  const records = await Promise.all(cfg.localCodex.profiles.map(inspect));
  if (op === "inventory") return report(records);
  const i = records.findIndex((r) => r.profile_key === key);
  if (i < 0 || !sha(key)) denied("unavailable");
  const p = cfg.localCodex.profiles[i],
    row = records[i];
  const loadSeat = async () => {
    const current = await load();
    if (current.localCodex?.enabled !== true || current.device?.id !== cfg.device.id ||
        current.localCodex.authorityDeviceId !== cfg.device.id || current.stateDir !== cfg.stateDir ||
        !current.localCodex.profiles.some((seat) => seat.id === p.id && seat.email === p.email))
      denied("unavailable");
    if (!policy.accountAllowedHere(current, "codex", p.id)) denied("other_machine");
    return current;
  };
  const revision = () => {
    const st = statSync(configPath, { bigint: true });
    return [st.dev, st.ino, st.ctimeNs, st.size].join("/");
  };
  const unchanged = (version) => {
    if (manager.configPath() !== configPath || revision() !== version) denied("unavailable");
  };
  if (op === "qualify") {
    if (row.reason === "qualification_expired") {
      const proof = await profiles.qualifyCodexProfile({
        config: cfg,
        id: p.id,
      });
      if (proof?.state !== "collected")
        return report({
          ...row,
          reason: proof?.reason === "profile_busy" ? "busy" : "unavailable",
        });
      pool = await getPool();
      return report(await inspect(p));
    }
    return report(row);
  }
  if (op === "observe") {
    const none = { reason: row.reason, usage: null, subject: null, plan: null };
    if (!row.ready && !["quota_limited", "reserve_held"].includes(row.reason)) return report(none);
    const profile = await profiles.resolveCodexProfile({
      config: await loadSeat(),
      id: p.id,
    });
    const result = await profiles.withQualifiedClient(
      { config: cfg, id: p.id },
      async (client, identity, status) => {
        const windows = status?.windows || [],
          now = Math.floor(Date.now() / 1000);
        const bucket = (kind, defaultSecs) => {
          const w = windows.find((w) => w.kind === kind);
          return w &&
            Number.isFinite(w.usedPercent) &&
            w.usedPercent >= 0 &&
            w.usedPercent <= 100
            ? {
                used: Math.round(w.usedPercent * 100),
                window_secs:
                  w.windowDurationMins > 0
                    ? w.windowDurationMins * 60
                    : defaultSecs,
                resets_at_secs: w.resetsAt ?? null,
              }
            : null;
        };
        let five_hour = bucket("primary", 18000);
        let weekly = bucket("secondary", 604800);
        if (!weekly && five_hour?.window_secs === 604800) {
          weekly = five_hour;
          five_hour = null;
        }
        const quota = capacity.summarizeCodexWindows(status, Date.now());
        const reason = quota.quotaLimited ? "quota_limited" : row.reason === "reserve_held" ? "reserve_held" : "ready";
        const native = await client.request("account/read", {
            refreshToken: false,
          }),
          limits = await client.request("account/rateLimits/read", {});
        const account = limits?.accountId ?? limits?.account_id,
          declared = native?.account?.accountId ?? native?.account?.account_id ?? native?.account?.id,
          plan =
            native?.account?.planType || limits?.rateLimits?.planType || null;
        if (
          (declared != null && account != null && declared !== account) ||
          native?.account?.type !== "chatgpt" ||
          native.account.email?.trim().toLowerCase() !== p.email ||
          !identity?.emailMatchesExpected
        )
          denied("unavailable");
        const subject =
          typeof account !== "string"
            ? null
            : [
                  "plus",
                  "pro",
                  "prolite",
                  "promax",
                  "pro_lite",
                  "pro_plus",
                  "free",
                  "go",
                ].includes(plan)
              ? account
              : JSON.stringify([account, p.email]);
        return {
          quota,
          reason,
          subject,
          plan,
          usage:
            five_hour || weekly
              ? {
                  observed_at_secs: now,
                  five_hour,
                  weekly,
                  groups: [],
                  earned_reset_available: false,
                }
              : null,
        };
      },
    );
    if (result.state !== "collected")
      return report({ ...none, reason: "unavailable" });
    const { quota, ...observation } = result.result;
    await sessions.managedProfileLock(profile, async () => {
      const version = revision();
      const latest = await profiles.resolveCodexProfile({config: await loadSeat(), id: p.id});
      if (!sameBinding(latest, profile) || latest.profileKey !== key || latest.accountKey !== row.identity)
        denied("unavailable");
      const file = join(profile.lockDir, "runtime-state.json");
      const ledger = (await files.readJSON(file, { optional: true })) ?? {
        version: 1,
      };
      unchanged(version);
      if (
        ledger.version === 1 &&
        !ledger.uncertain &&
        capacity.applyCodexQuota(ledger, quota, Date.now())
      )
        await files.writePrivate(file, ledger);
      unchanged(version);
    });
    return report(observation);
  }
  if (op !== "launch" || !row.ready)
    denied(row.reason === "ready" ? "unavailable" : row.reason);
  const bound = await profiles.resolveCodexProfile({ config: cfg, id: p.id });
  const opts = clientArgs(args);
  let child,
    completed,
    record,
    runningProfile,
    sent = false,
    canceled = false;
  const stop = (sig) => {
    canceled = true;
    if (child?.pid) {
      try {
        process.kill(-child.pid, sig);
      } catch {}
    }
  };
  const stopTerm = () => stop("SIGTERM");
  const stopHup = () => stop("SIGHUP");
  process.on("SIGTERM", stopTerm);
  process.on("SIGHUP", stopHup);
  try {
    await sessions.managedProfileLock(
      bound,
      async () => {
        const latest = await loadSeat();
        const profile = await profiles.resolveCodexProfile({
          config: latest,
          id: p.id,
          settle: true,
        });
        if (!sameBinding(profile, bound) || profile.profileKey !== key || profile.accountKey !== row.identity)
          denied("unavailable");
        const current = await sessions.managedSessions(profile);
        if (current.open.length) denied("needs_reconciliation");
        const ledger = await files.readJSON(
          join(profile.lockDir, "runtime-state.json"),
          { optional: true },
        );
        if (
          ledger?.uncertain ||
          ledger?.retryAfter > Date.now() ||
          (opts.model && capacity.modelHold(ledger, opts.model, Date.now()))
        )
          denied("quota_limited");
        const verified = await profiles.verifyCodexProfileAuth({
          config: latest,
          profile,
        });
        if (
          verified.identityVerified !== true ||
          verified.accountKey !== row.identity
        )
          denied("unavailable");
        if (
          capacity.summarizeCodexWindows(verified.status, Date.now())
            .quotaLimited
        )
          denied("quota_limited");
        if (canceled) denied("unavailable");
        runningProfile = profile;
        const sessionId = randomUUID(),
          operationId = randomUUID();
        record = await sessions.openManagedSession(profile, {
          sessionId,
          operationId,
          attemptId: sessionId,
          fence: 1,
        });
        const env = profiles.directCodexEnvironment(profile, process.env);
        child = spawn(
          vapor,
          ["__diocles-codex-foreground", profile.executable, ...opts.argv],
          { stdio: ["inherit", "inherit", "inherit", "pipe"], env },
        );
        completed = new Promise((done, fail) => {
          child.once("error", fail);
          child.once("exit", (code, signal) =>
            done(code ?? (signal ? 128 : 1)),
          );
        });
        completed.catch(noop);
        await new Promise((ok, no) => {
          child.once("spawn", ok);
          child.once("error", no);
        });
        record = await sessions.markManagedSession(profile, record, {
          pid: child.pid,
          pgid: child.pid,
        });
        // The foreground helper is still waiting on fd 3. Rebind after the last
        // durable custody write, then authorize only that specific child.
        const version = revision();
        const currentPolicy = await loadSeat();
        const finalProfile = await profiles.resolveCodexProfile({ config: currentPolicy, id: p.id });
        if (!sameBinding(finalProfile, profile))
          denied("unavailable");
        if (currentPolicy.reserveLastAccount === true) {
          const family = await capacity.localCodexCapacity(currentPolicy, Date.now(), {
            refresh: false,
            reserveOnly: true,
            // The selected work folder was qualified and authenticated under our
            // lock above. Counting that lock as another busy member would hold
            // the reserve a seat early. Diocles still checks every native ledger.
            inspect: (request) => request.id === p.id
              ? { ...profile, qualified: true, blocked: false, busy: false }
              : profiles.inspectCodexProfileQualification(request),
          });
          if (!family || family.holdBack !== false) denied("reserve_held");
        }
        unchanged(version);
        if (canceled) denied("unavailable");
        child.stdio[3].on("error", noop);
        child.stdio[3].end("G");
        sent = true;
      },
      { deadlineAt: Date.now() + 5000 },
    );
    process.exitCode = await completed;
  } finally {
    if (child && !sent) {
      child.stdio[3]?.destroy();
      await completed?.catch(noop);
    }
    if (record) {
      let gone = true;
      if (child?.pid) {
        try {
          process.kill(-child.pid, 0);
          gone = false;
        } catch (e) {
          gone = e.code === "ESRCH";
        }
      }
      await sessions.managedProfileLock(runningProfile, async () => {
        if (gone) await sessions.closeManagedSession(runningProfile, record);
        else
          await sessions.markManagedSession(runningProfile, record, {
            state: "fenced",
          });
      });
    }
    process.off("SIGTERM", stopTerm);
    process.off("SIGHUP", stopHup);
  }
}
function clientArgs(input) {
  const argv = [],
    switches = [
      "--no-alt-screen",
      "--full-auto",
      "--dangerously-bypass-approvals-and-sandbox",
      "--search",
    ];
  let model = null;
  for (let i = 0; i < input.length; i++) {
    const flag = input[i];
    if (flag === "--") {
      argv.push(...input.slice(i));
      break;
    }
    if (switches.includes(flag)) {
      argv.push(flag);
      continue;
    }
    if (
      [
        "--model",
        "-m",
        "--sandbox",
        "-s",
        "--ask-for-approval",
        "-a",
        "-c",
        "--config",
      ].includes(flag)
    ) {
      const value = input[++i];
      if (typeof value !== "string" || !value || value.startsWith("-"))
        denied("unavailable");
      if (
        (flag === "-c" || flag === "--config") &&
        !/^(model_reasoning_effort|model_verbosity)=[a-zA-Z0-9"_-]+$/.test(
          value,
        )
      )
        denied("unavailable");
      if (flag === "--model" || flag === "-m") model = value;
      argv.push(flag, value);
      continue;
    }
    denied("unavailable");
  }
  return {
    model,
    argv: [
      "-c",
      'model_provider="openai"',
      "-c",
      'forced_login_method="chatgpt"',
      "-c",
      'chatgpt_base_url="https://chatgpt.com/backend-api/"',
      "-c",
      'cli_auth_credentials_store="file"',
      ...argv,
    ],
  };
}
try {
  await run();
} catch (e) {
  if (op === "launch")
    process.stderr.write(
      `Managed Codex launch declined (${reasons.has(e?.reason) ? e.reason : "unavailable"}).\n`,
    );
  process.exitCode = 1;
}

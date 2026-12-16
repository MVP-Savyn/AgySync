import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");

const rustcInfo = execFileSync("rustc", ["-vV"], { encoding: "utf8" });
const hostLine = rustcInfo
  .split(/\r?\n/)
  .find((line) => line.startsWith("host:"));
if (!hostLine) {
  throw new Error("Could not determine rustc host triple");
}
const targetTriple =
  process.env.AGYSYNC_TARGET_TRIPLE || hostLine.replace("host:", "").trim();
const isWindows = targetTriple.includes("windows");
const exeSuffix = isWindows ? ".exe" : "";

const isRelease =
  process.env.TAURI_ENV_DEBUG !== "true" &&
  process.env.AGYSYNC_STAGE_DEBUG !== "1";

const profileDir = isRelease ? "release" : "debug";
const destDir = path.join(repoRoot, "apps", "agysync-gui", "src-tauri", "binaries");
fs.mkdirSync(destDir, { recursive: true });

if (targetTriple === "universal-apple-darwin") {
  const arches = ["aarch64-apple-darwin", "x86_64-apple-darwin"];
  const builtBins = [];
  for (const arch of arches) {
    const args = ["build", "-p", "agysync-cli", "--target", arch];
    if (isRelease) args.push("--release");
    console.log(`[stage-cli] cargo ${args.join(" ")}`);
    execFileSync("cargo", args, { cwd: repoRoot, stdio: "inherit" });
    const binPath = path.join(repoRoot, "target", arch, profileDir, "agysync-cli");
    builtBins.push(binPath);
    // Stage per-arch sidecar too so Tauri's universal bundler finds both triples cleanly
    const perArchDest = path.join(destDir, `agysync-cli-${arch}`);
    fs.copyFileSync(binPath, perArchDest);
    fs.chmodSync(perArchDest, 0o755);
  }
  const universalDest = path.join(destDir, "agysync-cli-universal-apple-darwin");
  console.log(`[stage-cli] lipo -create -> ${universalDest}`);
  execFileSync("lipo", ["-create", ...builtBins, "-output", universalDest], { stdio: "inherit" });
  fs.chmodSync(universalDest, 0o755);
  console.log(`[stage-cli] Staged universal macOS sidecar at ${universalDest}`);
} else {
  const cargoArgs = ["build", "-p", "agysync-cli"];
  if (isRelease) {
    cargoArgs.push("--release");
  }
  if (process.env.AGYSYNC_TARGET_TRIPLE) {
    cargoArgs.push("--target", targetTriple);
  }

  console.log(`[stage-cli] cargo ${cargoArgs.join(" ")}`);
  execFileSync("cargo", cargoArgs, { cwd: repoRoot, stdio: "inherit" });

  const builtBinary = process.env.AGYSYNC_TARGET_TRIPLE
    ? path.join(repoRoot, "target", targetTriple, profileDir, `agysync-cli${exeSuffix}`)
    : path.join(repoRoot, "target", profileDir, `agysync-cli${exeSuffix}`);

  const destBinary = path.join(destDir, `agysync-cli-${targetTriple}${exeSuffix}`);
  fs.copyFileSync(builtBinary, destBinary);
  if (!isWindows) {
    fs.chmodSync(destBinary, 0o755);
  }
  console.log(`[stage-cli] Staged ${destBinary}`);
}

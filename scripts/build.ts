import { copyFileSync, mkdirSync } from "node:fs";
import { join, resolve } from "node:path";

const root = resolve(import.meta.dir, "..");
const exe = process.platform === "win32" ? ".exe" : "";

// The Rust backend owns sessions, storage and providers; it ships next to the UI binary.
const cargo = Bun.spawn(["cargo", "build", "--release", "--locked", "--manifest-path", "backend/Cargo.toml"], {
    cwd: root, stdout: "inherit", stderr: "inherit",
    // MSVC builds would otherwise need the Visual C++ runtime installed on the user's machine.
    env: { ...process.env, CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS: "-C target-feature=+crt-static" },
});
if (await cargo.exited !== 0) process.exit(1);
mkdirSync(join(root, "dist"), { recursive: true });
copyFileSync(join(root, "backend", "target", "release", `nightowl-backend${exe}`), join(root, "dist", `nightowl-backend${exe}`));

const output = `dist/nightowl${exe}`;
const child = Bun.spawn([
    process.execPath, "build", "--compile",
    "--no-compile-autoload-dotenv", "--no-compile-autoload-bunfig",
    "--outfile", output, "packages/cli/src/index.tsx",
], { cwd: root, stdout: "inherit", stderr: "inherit" });
const code = await child.exited;
if (code !== 0) process.exit(code);
console.log(`Built ${output} and dist/nightowl-backend${exe} for ${process.platform}/${process.arch}. Test on the target OS before distributing.`);

import { copyFileSync, existsSync, mkdirSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkgRoot = path.resolve(__dirname, "..");

const libName =
	process.platform === "darwin"
		? "libporcupine_native.dylib"
		: process.platform === "win32"
			? "porcupine_native.dll"
			: "libporcupine_native.so";

const src = path.join(pkgRoot, "target", "release", libName);
if (!existsSync(src)) {
	console.error(`Expected compiled Rust library at ${src}`);
	process.exit(1);
}

const destDir = path.join(pkgRoot, "prebuilds", `${process.platform}-${process.arch}`);
mkdirSync(destDir, { recursive: true });
const dest = path.join(destDir, "porcupine-native.node");
copyFileSync(src, dest);
console.log(`Copied ${src} -> ${dest}`);

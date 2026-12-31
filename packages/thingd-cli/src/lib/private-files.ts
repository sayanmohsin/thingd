import { randomUUID } from "node:crypto";
import {
  closeSync,
  constants,
  createWriteStream,
  fchmodSync,
  fstatSync,
  ftruncateSync,
  openSync,
  renameSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";

/** Open a regular file without following a final symlink and restrict its permissions. */
function openPrivateOutput(path: string): number {
  const fd = openSync(path, constants.O_WRONLY | constants.O_CREAT | constants.O_NOFOLLOW, 0o600);
  try {
    if (!fstatSync(fd).isFile()) {
      throw new Error("Output must be a regular file");
    }
    fchmodSync(fd, 0o600);
    ftruncateSync(fd, 0);
    return fd;
  } catch (error) {
    closeSync(fd);
    throw error;
  }
}

export function writePrivateFileSync(path: string, content: string): void {
  const fd = openPrivateOutput(path);
  try {
    writeFileSync(fd, content, "utf8");
  } finally {
    closeSync(fd);
  }
}

export function createPrivateWriteStream(path: string) {
  return createWriteStream(path, { fd: openPrivateOutput(path), encoding: "utf8" });
}

export function replacePrivateFileSync(path: string, content: string): void {
  const temporary = `${path}.${randomUUID()}.tmp`;
  const fd = openSync(temporary, "wx", 0o600);
  try {
    try {
      writeFileSync(fd, content, "utf8");
    } finally {
      closeSync(fd);
    }
    renameSync(temporary, path);
  } finally {
    try {
      unlinkSync(temporary);
    } catch {
      // The rename normally removes the temporary path.
    }
  }
}

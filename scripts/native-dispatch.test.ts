import { describe, expect, test } from "bun:test";
import { join, resolve } from "node:path";

const ROOT = resolve(import.meta.dirname, "..");
const BRIDGE = join(ROOT, "src-tauri/src/native_bridge");
const METHOD = /"([a-z0-9]+(?:_[a-z0-9]+)+)"/g;

/* Every method the engine answers: the bridge's own, the generated table's and
 * those written by hand. An arm may answer several names. */
async function answered(): Promise<Set<string>> {
  const names = new Set<string>();
  for (const file of ["mod.rs", "dispatch.rs", "written.rs"]) {
    const source = await Bun.file(join(BRIDGE, file)).text();
    // The settings feed is answered before the table is reached.
    for (const [, name] of source.matchAll(/method == "([a-z0-9_]+)" \{/g)) {
      names.add(name);
    }
    for (const [arm] of source.matchAll(
      /^ {8}"[a-z0-9_]+"(?:\s*\|\s*"[a-z0-9_]+")*\s*=>/gm,
    )) {
      for (const [, name] of arm.matchAll(/"([a-z0-9_]+)"/g)) {
        names.add(name);
      }
    }
  }
  return names;
}

/* The arguments of the call or declaration whose "(" is at `open`, split on
 * the commas between them. */
function split(source: string, open: number, generics = false): string[] {
  const parts: string[] = [];
  let depth = 0;
  let quoted = false;
  let start = open + 1;
  for (let at = open; at < source.length; at++) {
    const char = source[at];
    if (quoted) {
      if (char === "\\") at++;
      else if (char === '"') quoted = false;
    } else if (char === '"') {
      quoted = true;
    } else if ("([{".includes(char)) {
      depth++;
    } else if (generics && char === "<") {
      depth++;
    } else if (generics && char === ">" && source[at - 1] !== "-") {
      depth--;
    } else if (")]}".includes(char)) {
      if (--depth === 0) return [...parts, source.slice(start, at)];
    } else if (char === "," && depth === 1) {
      parts.push(source.slice(start, at));
      start = at + 1;
    }
  }
  return parts;
}

/* Every method the Mac app names: to `request` itself, and to each function
 * of its own that takes one as `method` or `command` and passes it on. A name
 * picked by a condition gives both. One returned from a closure is not seen. */
async function requested(): Promise<Map<string, string>> {
  const sources = new Map<string, string>();
  for await (const path of new Bun.Glob("macos/Sona/**/*.swift").scan(ROOT)) {
    sources.set(path, await Bun.file(join(ROOT, path)).text());
  }
  const takers = new Map<string, { at: number; label?: string }[]>();
  for (const source of sources.values()) {
    for (const found of source.matchAll(/\bfunc (\w+)(?:<[^>]*>)?\s*\(/g)) {
      const parts = split(source, found.index + found[0].length - 1, true);
      for (const [at, part] of parts.entries()) {
        const taken =
          /^\s*(\w+)(?:\s+\w+)?\s*:\s*String\s*$/.test(part) &&
          /\b(?:method|command)\s*:/.test(part);
        if (!taken) continue;
        const label = part.trim().split(/\W/)[0];
        takers.set(found[1], [
          ...(takers.get(found[1]) ?? []),
          { at, label: label === "_" ? undefined : label },
        ]);
      }
    }
  }
  const methods = new Map<string, string>();
  const call = new RegExp(
    `(?<!func )\\b(${[...takers.keys()].join("|")})\\(`,
    "g",
  );
  for (const [path, source] of sources) {
    for (const found of source.matchAll(call)) {
      const parts = split(source, found.index + found[0].length - 1);
      for (const { at, label } of takers.get(found[1]) ?? []) {
        const part = parts[at] ?? "";
        // One under another label belongs to a function of the same name.
        if (/^\s*(\w+)\s*:/.exec(part)?.[1] !== label) continue;
        for (const [, name] of part.matchAll(METHOD)) methods.set(name, path);
      }
    }
    // One picked before the call: a constant, or a property's body.
    for (const found of source.matchAll(
      /\b(?:let|var) (?:method|command)\b(?:[^\n{]*\{)?/g,
    )) {
      const last = found.index + found[0].length - 1;
      const picked =
        source[last] === "{"
          ? split(source, last).join(",")
          : source.slice(found.index, source.indexOf("\n", found.index));
      for (const [, name] of picked.matchAll(METHOD)) methods.set(name, path);
    }
  }
  return methods;
}

describe("the Mac app's requests to the engine", () => {
  /* Regenerating the table once dropped 99 requests written into it by hand:
   * the app compiled, and the inbox, labels, imports and deleting a task all
   * answered "unknown method". */
  test("every one has an answer", async () => {
    const answers = await answered();
    const methods = await requested();
    const unknown = [...methods].filter(([name]) => !answers.has(name));

    // Each reaches `request` its own way: passed on, past a generic argument,
    // under a label, from a constant and from a property.
    for (const name of [
      "change_work_close_parents_setting",
      "change_ptt_setting",
      "conversation_reel_for_loop",
      "planning_accept_suggestion",
      "work_attachment_attach_file",
    ]) {
      expect(methods.has(name)).toBe(true);
    }
    expect(unknown).toEqual([]);
  });

  test("the generated table is what the generator writes", () => {
    const check = Bun.spawnSync(
      ["python3", "scripts/gen_native_dispatch.py", "--check"],
      { cwd: ROOT },
    );

    expect(check.stderr.toString()).toBe("");
    expect(check.exitCode).toBe(0);
  });
});

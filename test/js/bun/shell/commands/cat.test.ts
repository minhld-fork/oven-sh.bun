import type { FileSink } from "bun";
import { describe, expect, test } from "bun:test";
import { bunEnv, bunExe, isLinux, isWindows } from "harness";
import { closeSync, openSync } from "node:fs";

// On POSIX the builtin `cat` is only used with this flag set (see
// `Kind::DISABLED_ON_POSIX`); without it `cat` is the system binary. On Windows
// the builtin is the default and the flag does nothing.
const builtinEnv = { ...bunEnv, BUN_ENABLE_EXPERIMENTAL_SHELL_BUILTINS: "1" };

// Code for a child bun that runs `script` and prints the script's stdout
// followed by an `exit=<code>` trailer. A hang or a crash in the child shows up
// as a missing trailer. (Both go through process.stdout: console.log takes a
// separate path to fd 1 and can overtake a large pending process.stdout.write.)
// With `gated`, the script only starts once a fetch of RELEASE_URL returns.
function childCode(script: string, quiet: boolean, gated = false): string {
  const gate = gated ? `await (await fetch(process.env.RELEASE_URL)).text(); ` : "";
  const run = `Bun.$\`\${{ raw: ${JSON.stringify(script)} }}\`.nothrow()`;
  const trailer = `process.stdout.write("exit=" + r.exitCode + "\\n");`;
  return quiet
    ? `${gate}const r = await ${run}.quiet(); process.stdout.write(r.stdout); ${trailer}`
    : `${gate}const r = await ${run}; ${trailer}`;
}

type Stdin =
  // Written to a pipe that is closed right away, so stdin reaches EOF.
  | { input: string }
  // The event loop cannot poll a directory or /dev/null, so every `cat`
  // reading stdin fails to start.
  | { unpollable: string };

function spawnChild(script: string, stdin: Stdin, quiet: boolean) {
  const cmd = [bunExe(), "-e", childCode(script, quiet)];
  if ("unpollable" in stdin) {
    const fd = openSync(stdin.unpollable, "r");
    try {
      return Bun.spawn({ cmd, env: builtinEnv, stdin: fd, stdout: "pipe", stderr: "pipe" });
    } finally {
      closeSync(fd);
    }
  }
  const proc = Bun.spawn({ cmd, env: builtinEnv, stdin: "pipe", stdout: "pipe", stderr: "pipe" });
  proc.stdin.write(stdin.input);
  proc.stdin.end();
  return proc;
}

async function runScript(script: string, stdin: Stdin, { quiet = true } = {}) {
  await using proc = spawnChild(script, stdin, quiet);
  const [stdout, stderr, exitCode] = await Promise.all([proc.stdout.text(), proc.stderr.text(), proc.exited]);
  return { stdout, stderr, exitCode };
}

// Runs `script` (captured output) in a child whose stdin `prepare` has finished
// with before the script starts: the child blocks on a fetch until then. The
// first wakeup of the script's stdin reader therefore sees everything `prepare`
// did at once, for example the data together with the hang-up. `wrap` turns
// the bun command line into the one to spawn.
async function runScriptOnPreparedStdin(
  script: string,
  prepare: (stdin: FileSink) => unknown,
  wrap: (bun: string[]) => string[] = bun => bun,
) {
  const pinged = Promise.withResolvers<(response: Response) => void>();
  await using server = Bun.serve({
    port: 0,
    fetch: () => new Promise<Response>(release => pinged.resolve(release)),
  });
  await using proc = Bun.spawn({
    cmd: wrap([bunExe(), "-e", childCode(script, true, true)]),
    env: { ...builtinEnv, RELEASE_URL: server.url.href },
    stdin: "pipe",
    stdout: "pipe",
    stderr: "pipe",
  });
  const exitedEarly = proc.exited.then(code => {
    throw new Error(`the child exited with code ${code} before it asked to start the script`);
  });
  const release = await Promise.race([pinged.promise, exitedEarly]);
  await prepare(proc.stdin);
  release(new Response());
  const [stdout, stderr, exitCode] = await Promise.all([proc.stdout.text(), proc.stderr.text(), proc.exited]);
  return { stdout, stderr, exitCode };
}

// Every `cat` reading the script's stdin (or a pipeline stage's stdin)
// registers on the single IOReader owned by that fd. Once the first `cat` has
// consumed a read (EOF or error), a later `cat` on the same fd must be the only
// listener notified by the read that serves it: on POSIX a new read of the fd,
// on Windows (where the reader closes the fd at EOF) the EOF already reached.
describe("cat (builtin) sharing one stdin reader", () => {
  describe("after the first cat reached EOF", () => {
    const scripts: [script: string, stdout: string][] = [
      ["cat; echo ---; cat", "hi\n---\n"],
      ["cat && echo --- && cat", "hi\n---\n"],
      // The second restart starts from a reader that was already restarted once.
      ["cat; cat; cat", "hi\n"],
      // On Windows every cat after the first finishes on the spot, from inside
      // the previous cat's completion. The debug build asserts (Yield.rs) if
      // those completions nest instead of following each other on the same
      // trampoline, which takes four or more cats in a row to show.
      ["cat; cat; cat; cat; cat; cat; echo ---", "hi\n---\n"],
      // The subshell / if node is allocated before the second cat, so the second
      // cat does not reuse the first cat's node id: a listener entry left over
      // from the first cat would be dispatched to a node that is not a cat.
      ["cat; (echo ---; cat)", "hi\n---\n"],
      ["cat; if true; then echo ---; cat; fi", "hi\n---\n"],
    ];

    // With captured output, the first cat's completion runs the rest of the
    // script synchronously, so the second cat registers from inside the
    // reader's EOF callback.
    describe("captured stdout", () => {
      test.concurrent.each(scripts)("%s", async (script, expected) => {
        const result = await runScript(script, { input: "hi\n" });
        expect(result).toEqual({ stdout: `${expected}exit=0\n`, stderr: "", exitCode: 0 });
      });
    });

    // With stdout going through an IOWriter, a command can also complete from a
    // write callback, after the EOF callback has returned.
    describe("inherited stdout", () => {
      test.concurrent.each(scripts)("%s", async (script, expected) => {
        const result = await runScript(script, { input: "hi\n" }, { quiet: false });
        expect(result).toEqual({ stdout: `${expected}exit=0\n`, stderr: "", exitCode: 0 });
      });
    });

    test.concurrent("input spanning several reads", async () => {
      const input = Buffer.alloc(300_000, "abcdefghij\n").toString();
      const result = await runScript("cat; cat", { input });
      expect(result.stderr).toBe("");
      expect(result.stdout.length).toBe(input.length + "exit=0\n".length);
      expect(result.stdout).toBe(`${input}exit=0\n`);
      expect(result.exitCode).toBe(0);
    });

    test.concurrent("stdin of a pipeline stage", async () => {
      const result = await runScript("echo hi | (cat; echo ---; cat)", { input: "" });
      expect(result).toEqual({ stdout: "hi\n---\nexit=0\n", stderr: "", exitCode: 0 });
    });

    // Bun.spawn's stdin pipe is a socketpair on POSIX; this is the same thing
    // over an actual pipe. (On Windows it is a pipe to begin with.)
    test.concurrent.skipIf(isWindows)("stdin is a pipe", async () => {
      await using proc = Bun.spawn({
        cmd: ["sh", "-c", 'printf "hi\\n" | "$0" -e "$1"', bunExe(), childCode("cat; echo ---; cat", true)],
        env: builtinEnv,
        stdout: "pipe",
        stderr: "pipe",
      });
      const [stdout, stderr, exitCode] = await Promise.all([proc.stdout.text(), proc.stderr.text(), proc.exited]);
      expect({ stdout, stderr, exitCode }).toEqual({ stdout: "hi\n---\nexit=0\n", stderr: "", exitCode: 0 });
    });

    // On a pipe the new read only reports EOF again, which looks the same as
    // completing the second cat on the spot. A tty's EOF (^D) is used up by the
    // read that sees it, so here the second cat only finishes if it really reads
    // the fd again and gets the input typed after the first cat is done. POSIX
    // only: on Windows the fd is closed at the first EOF, so the second cat
    // finishes on the spot there (the cases above).
    test.concurrent.skipIf(isWindows)("stdin is a tty: the second cat reads the input typed for it", async () => {
      let output = "";
      const separator = Promise.withResolvers<void>();
      const trailer = Promise.withResolvers<void>();
      await using proc = Bun.spawn({
        cmd: [bunExe(), "-e", childCode("cat; echo ---; cat", false)],
        env: builtinEnv,
        terminal: {
          data(_, chunk) {
            output += Buffer.from(chunk).toString();
            if (output.includes("---\n")) separator.resolve();
            if (/exit=\d+\n/.test(output)) trailer.resolve();
          },
          // Fires once the exited child's output has all been delivered, so a
          // child that dies early fails the await below instead of timing out.
          // (A no-op for whichever promise the output above already resolved.)
          exit() {
            const error = new Error(`child exited early, output so far: ${JSON.stringify(output)}`);
            (output.includes("---\n") ? trailer : separator).reject(error);
          },
        },
      });
      await using terminal = proc.terminal!;
      // Same values on Linux and macOS. Without these the typed input would be
      // echoed into `output` and the child's "\n" would come back as "\r\n".
      // The child has nothing to read yet, so nothing has been output either.
      const ECHO = 0x8;
      const OPOST = 0x1;
      terminal.localFlags &= ~ECHO;
      terminal.outputFlags &= ~OPOST;
      terminal.write("hi\n\x04");
      await separator.promise;
      terminal.write("more\n\x04");
      await trailer.promise;
      expect(output).toBe("hi\n---\nmore\nexit=0\n");
      expect(await proc.exited).toBe(0);
    });

    // The first cat fails its stdout write from inside the read that delivered
    // the chunk and unregisters itself. With captured output the rest of the
    // script runs before that read continues: the second cat joins it and is
    // served by its EOF, and a third cat, started from the second one's EOF
    // notification, reads the fd again. With stdout going through an IOWriter,
    // `echo` completes later, so the first read stops with nobody listening
    // and the second cat starts a new one.
    describe.if(isLinux)("first cat unregistering mid-read", () => {
      const first = "cat > /dev/full || echo first-failed";
      test.concurrent.each([
        [`${first}; cat && echo second-ok`, true, "first-failed\nsecond-ok\n"],
        [`${first}; cat && echo second-ok; cat && echo third-ok`, true, "first-failed\nsecond-ok\nthird-ok\n"],
        [`${first}; cat && echo second-ok; /bin/true`, true, "first-failed\nsecond-ok\n"],
        [`${first}; cat && echo second-ok`, false, "first-failed\nsecond-ok\n"],
      ])("%s (quiet: %p)", async (script, quiet, expected) => {
        const result = await runScript(script, { input: "hi\n" }, { quiet });
        expect(result).toEqual({ stdout: `${expected}exit=0\n`, stderr: "", exitCode: 0 });
      });

      // The same with the hang-up guaranteed to be in the wakeup that delivers
      // the chunk: the read then runs on to EOF by itself after the second cat
      // joined it. A second read armed for that cat as well would report EOF
      // once more while the script is in `/bin/true`, whose node reuses the
      // second cat's id: `panic: Cmd Node#2 is not running a builtin`.
      test.concurrent("stdin hung up before the script starts", async () => {
        const result = await runScriptOnPreparedStdin(`${first}; cat && echo second-ok; /bin/true`, async stdin => {
          stdin.write("hi\n");
          await stdin.end();
        });
        expect(result).toEqual({ stdout: "first-failed\nsecond-ok\nexit=0\n", stderr: "", exitCode: 0 });
      });
    });
  });

  // A reader that cannot start completes its cat from `start()`. What these pin
  // down is that the failure is reported to that cat only, and that a row of
  // such cats completes on one trampoline (the debug build asserts in Yield.rs
  // when the completions nest).
  describe("after the first cat failed to start reading", () => {
    test.concurrent.each([
      "cat || echo first-failed; echo ---; cat || echo second-failed",
      // Second cat in a node id different from the first cat's (see above).
      "cat || echo first-failed; (echo ---; cat) || echo second-failed",
    ])("%s", async script => {
      const result = await runScript(script, { unpollable: import.meta.dir });
      expect(result).toEqual({ stdout: "first-failed\n---\nsecond-failed\nexit=0\n", stderr: "", exitCode: 0 });
    });

    test.concurrent("four cats in a row", async () => {
      const script = "cat || echo 1; cat || echo 2; cat || echo 3; cat || echo 4; echo ---";
      const result = await runScript(script, { unpollable: import.meta.dir });
      expect(result).toEqual({ stdout: "1\n2\n3\n4\n---\nexit=0\n", stderr: "", exitCode: 0 });
    });

    // `stdin: "ignore"` in Bun.spawn is the same thing.
    test.concurrent.skipIf(isWindows)("stdin is /dev/null", async () => {
      const result = await runScript("cat; (cat); echo done", { unpollable: "/dev/null" });
      expect(result).toEqual({ stdout: "done\nexit=0\n", stderr: "", exitCode: 0 });
    });

    // Here the reader that cannot start is the one of a file operand, and the
    // cat is the last stage of a pipeline. Completed from inside its own start,
    // it took the pipeline down under the code that was still starting it:
    // `panic: expected Node::Pipeline at Node#2, got Free`.
    test.concurrent.skipIf(isWindows)("as the last stage of a pipeline", async () => {
      const result = await runScript("true | cat /; echo end", { input: "" });
      expect(result).toEqual({ stdout: "end\nexit=0\n", stderr: "", exitCode: 0 });
    });
  });

  // The child's stdin is a socket whose peer closes with data of the child's
  // still unread (the line the `sh` wrapper writes into fd 0). The kernel then
  // hands the child what the peer wrote, fails one read with ECONNRESET and
  // reports EOF after that. A system `cat` run twice gets exactly that: the
  // first one fails after the data, the second one sees EOF.
  test.concurrent.skipIf(!isLinux)("a cat after a failed read of stdin reads the fd again", async () => {
    const input = Buffer.alloc(8192, "x").toString();
    const result = await runScriptOnPreparedStdin(
      "cat || echo first-failed; cat && echo second-ok",
      async stdin => {
        stdin.write(input);
        await stdin.end();
      },
      bun => ["sh", "-c", 'echo unread >&0; exec "$0" "$@"', ...bun],
    );
    expect(result.stdout.length).toBe(input.length + "first-failed\nsecond-ok\nexit=0\n".length);
    expect(result).toEqual({ stdout: `${input}first-failed\nsecond-ok\nexit=0\n`, stderr: "", exitCode: 0 });
  });
});

// Runs, in a child bun, a script whose first `cat` reads the script's stdin and
// dies on its first chunk, then (once the test allows the script to go on) a
// second reader of the same stdin. The script's stdout is not captured, so
// `echo` goes through the event loop and the second reader only starts after
// the test has seen `ready`.
//
// The `fetch` in the middle blocks the script between the two readers for as
// long as the test wants: everything written to stdin in the meantime arrives
// while no builtin is reading it, and a real shell would leave it in the fd
// for the second reader.
const twoReadersCode = `
  const result = await Bun.$\`\${{ raw: process.env.FIRST_READER }};
    \${process.execPath} -e \${"await (await fetch(process.env.RELEASE_URL)).text()"};
    echo ready;
    \${{ raw: process.env.SECOND_READER }}\`.nothrow();
  process.stdout.write("exit=" + result.exitCode + "\\n");
`;

// Several reads' worth on every platform (the posix reader reads up to 256 KiB
// at a time, the Windows one 64 KiB), so the second reader also has to keep
// reading after the first chunk it gets.
const secondReaderInput = Buffer.alloc(300_000, "second reader's input\n").toString();

async function runTwoReaders(
  firstReader: string,
  secondReader: string,
  { writeInputAfter }: { writeInputAfter: "first reader died" | "second reader started" },
) {
  const pinged = Promise.withResolvers<(response: Response) => void>();
  await using server = Bun.serve({
    port: 0,
    fetch: () => new Promise<Response>(release => pinged.resolve(release)),
  });
  await using proc = Bun.spawn({
    cmd: [bunExe(), "-e", twoReadersCode],
    env: {
      ...builtinEnv,
      FIRST_READER: firstReader,
      SECOND_READER: secondReader,
      RELEASE_URL: server.url.href,
    },
    stdin: "pipe",
    stdout: "pipe",
    stderr: "pipe",
  });

  let stdout = "";
  const decoder = new TextDecoder();
  const ready = Promise.withResolvers<void>();
  const stdoutClosed = (async () => {
    for await (const chunk of proc.stdout) {
      stdout += decoder.decode(chunk, { stream: true });
      if (stdout.includes("ready\n")) ready.resolve();
    }
  })();
  const exitedEarly = proc.exited.then(code => {
    throw new Error(
      `the child exited with code ${code} before printing ready; stdout so far: ${JSON.stringify(stdout)}`,
    );
  });

  // The first reader gets this line, tries to write it and dies; the script
  // reaches the `fetch` only once it has.
  proc.stdin.write("first reader's input\n");
  proc.stdin.flush();
  const release = await Promise.race([pinged.promise, exitedEarly]);
  if (writeInputAfter === "first reader died") {
    // Not flushed to completion here: more than the pipe holds is written, and
    // the rest can only go out once the second reader is consuming.
    proc.stdin.write(secondReaderInput);
    proc.stdin.flush();
  }
  release(new Response());
  await Promise.race([ready.promise, exitedEarly]);
  if (writeInputAfter === "second reader started") {
    proc.stdin.write(secondReaderInput);
  }
  await proc.stdin.end();

  const [stderr, exitCode] = await Promise.all([proc.stderr.text(), proc.exited, stdoutClosed]);
  return { stdout, stderr, exitCode };
}

function expectAllOfTheInput(result: Awaited<ReturnType<typeof runTwoReaders>>) {
  const expected = `ready\n${secondReaderInput}exit=0\n`;
  expect(result.stderr).toBe("");
  // Sizes first: when the second reader misses part of the input, a diff of
  // 300 KB of identical lines says less than the two sizes do.
  expect(result.stdout.length).toBe(expected.length);
  expect(result).toEqual({ stdout: expected, stderr: "", exitCode: 0 });
}

describe("cat (builtin) that stops reading stdin leaves the rest of stdin to the next reader", () => {
  describe.each([
    // `true` exits at once, so the first cat's write of its first chunk fails
    // with EPIPE later, from the event loop, after the read that delivered the
    // chunk was already re-armed.
    ["fails to write to a pipe nobody reads", "cat | true", true],
    // The write to /dev/full fails synchronously, while the chunk is being
    // delivered, so the first cat is gone before the read that delivered it
    // decides whether to re-arm.
    ["fails to write to /dev/full", "cat > /dev/full", isLinux],
  ])("first cat %s", (_, firstReader, supported) => {
    // Not concurrent: each of these runs three bun processes one after the
    // other and moves 300 KB through a shell. Next to the other cases of this
    // file that gets close to the default timeout on a debug build.
    test.skipIf(!supported)("a later builtin cat prints the input written in between", async () => {
      expectAllOfTheInput(await runTwoReaders(firstReader, "cat", { writeInputAfter: "first reader died" }));
    });

    // On Windows the read that was in flight when the first cat died cannot be
    // cancelled, so the shell keeps that one chunk for a later builtin only; a
    // subprocess seeing everything is a POSIX guarantee.
    test.skipIf(!supported || isWindows)("a later subprocess prints the input written in between", async () => {
      expectAllOfTheInput(await runTwoReaders(firstReader, "/bin/cat", { writeInputAfter: "first reader died" }));
    });

    test.skipIf(!supported)("a later builtin cat reads input written after it started", async () => {
      expectAllOfTheInput(await runTwoReaders(firstReader, "cat", { writeInputAfter: "second reader started" }));
    });
  });

  // Here the writer is gone before the first read and more than one read's
  // worth is queued. After a hang-up the reader keeps reading until EOF without
  // going back to the event loop, so it has to stop by itself when the first
  // cat dies on the first chunk: the rest belongs to the next command, here a
  // subprocess, which only sees what is still in the fd. (`/bin/true` runs
  // first so that the subprocess cannot win a race against a reader that does
  // not stop.)
  test.concurrent.skipIf(!isLinux)("also after the writer hung up: a later subprocess gets the rest", async () => {
    // PIPE_READ_BUFFER_SIZE (src/io/pipe_read_scratch.rs): what the first cat
    // gets in its one read.
    const readSize = 256 * 1024;
    const queued = 300_000;
    // A pipe made large enough for all of it (F_SETPIPE_SZ), filled and closed
    // before the child exists.
    const hungUpPipe = `
import fcntl, os, sys
r, w = os.pipe()
fcntl.fcntl(w, 1031, 1 << 20)
os.write(w, b"x" * int(sys.argv[1]))
os.close(w)
os.dup2(r, 0)
os.execv(sys.argv[2], sys.argv[2:])
`;
    await using proc = Bun.spawn({
      cmd: [
        "python3",
        "-c",
        hungUpPipe,
        String(queued),
        bunExe(),
        "-e",
        childCode("cat > /dev/full || echo first-failed; /bin/true; /bin/cat", true),
      ],
      env: builtinEnv,
      stdin: "ignore",
      stdout: "pipe",
      stderr: "pipe",
    });
    const [stdout, stderr, exitCode] = await Promise.all([proc.stdout.text(), proc.stderr.text(), proc.exited]);
    const expected = `first-failed\n${Buffer.alloc(queued - readSize, "x").toString()}exit=0\n`;
    expect(stderr).toBe("");
    expect(stdout.length).toBe(expected.length);
    expect({ stdout, exitCode }).toEqual({ stdout: expected, exitCode: 0 });
  });
});

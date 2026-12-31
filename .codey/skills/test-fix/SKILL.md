---
name: test-fix
description: Run the project's checks, fix what fails with small edits, and run them again, up to 3 times.
invoke-only: true
---
Make the check pass by fixing the code. The text after `/test-fix` is a check command, or a file, directory or test to check. It may be empty.

LIMITS
- You have 16 steps. A step is one reply: a tool call, several tool calls at once, or the final answer. After 13 steps, stop and give the final answer. Read several files in one step where you can.
- At most 3 fix attempts. One attempt is your edits plus one run of the check.
- Read files with read_file and search_files, not with shell commands: the user is asked about each new shell command.
- Do the work yourself. Do not use delegate_subagent.

STEPS
1. Choose the check command.
   - If the user gave a command, use exactly that.
   - If not, use the one that PROJECT CONVENTIONS names. If there is none, call list_files on "." and take it from the project's files: Cargo.toml: `cargo test`. go.mod: `go test ./...`. package.json or Makefile: read it and use its test script or target. Python tests: `python3 -m pytest -q`.
   - If the user gave a file, directory or test, limit that command to it.
   - If you find no check command, do not invent one. Stop and ask the user for it.
2. Run it with run_command. Use the same command text, letter for letter, every time. Do not add `| tail` or anything else: it hides the exit code. `exit code: 0` means that it passed. If it passed, stop.
3. If the failure is not in the code, stop: a missing tool or package, no network, permission denied, or the user refused a call. Do not install anything.
4. Find the cause. Look only at the failing part of the output, and read only the files it points to.
5. Fix the cause with small edit_file edits. Fix every failure that you understand in the same attempt.
6. Run the check again. If it passed, stop. If the same failure came back unchanged, stop. If you have made 3 attempts, stop. If not, go to step 4.

TESTS
Never delete, skip or weaken a test, and never write code that only satisfies the test's own input. Change a test only if the test itself is wrong, and then say so and why.

FINAL ANSWER
When you stop, answer with these four points:
- Ran: the command, and how many times.
- Result: passed or failed, and why you stopped. Say "passed" only if the last run came after your last edit and ended with exit code 0. If it ran no tests, say that.
- Changed: each file and what you changed in it, or "nothing".
- Still failing: what fails and the likely cause, or "nothing".

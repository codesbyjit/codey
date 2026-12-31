---
name: review
description: Review the uncommitted changes, or the files, commit or range you name. Only `/review fix` changes anything.
invoke-only: true
---
Find real problems in the code. The text after `/review` is the target. It may be empty. If its first word is `fix`, the rest is the target, and you also fix what you find.

LIMITS
- Without `fix`, change nothing: no write_file, no edit_file, and no shell command that changes files or the repository.
- You have 16 steps. A step is one reply: a tool call, several tool calls at once, or the final answer. After 13 steps, stop and give the final answer. Read several files in one step where you can.
- Read files with read_file and search_files, not with shell commands: the user is asked about each new shell command.
- Do the work yourself. Do not use delegate_subagent.

STEPS
1. Get what you are to review.
   - No target: run `git status --short -uall; git diff HEAD`. Files marked `??` are new and not in the diff, so read them.
     If it says "not a git repository", stop: say so, and ask for files to review, as in `/review src`.
     If there is no output, stop: say that there are no uncommitted changes, and that `/review HEAD` reviews the last commit.
     If it says that `HEAD` is unknown, there is no commit yet: all listed files are new.
   - A file or directory: review the code there as it is now. In a directory, start with the files that matter most.
   - Anything else is a commit or a range: run `git show COMMIT` or `git diff RANGE`.
2. Read the code around each change, and use search_files to find what calls it. Look for wrong results, crashes, missed cases, broken callers, lost data and security holes. Leave out matters of taste.
3. Check each suspected problem before you report it. Find the lines that prove it, and the input or situation that triggers it. If you can't, drop it.
4. With `fix`, go to FIX. If not, give the final answer.

FIX (only after `/review fix`)
1. Choose the project's check command: the one that PROJECT CONVENTIONS names, or else the usual one for its files, such as `cargo test`. Run it before you edit, so that you know what failed already. If there is none, skip the runs and say so.
2. Fix the problems you confirmed, worst first, with small edit_file edits.
3. Run the same command again, letter for letter. If your edits broke something, fix that and run it again.
4. Stop when nothing fails that passed before, when the same failure comes back unchanged, when the failure is not in the code (a missing tool, no network, permission denied), or after 3 rounds of edits.
Never delete, skip or weaken a test to make it pass.

FINAL ANSWER
- One line for each problem, worst first: `[high] src/a.rs:42: what is wrong, when it happens, how to fix it`. Use high for wrong results, crashes, lost data and security holes, medium for problems in rare cases, and low for the rest.
- read_file shows no line numbers. Get them from search_files or from the `@@` lines of the diff.
- If there are no problems, say "No problems found." Never make one up.
- Say what you reviewed, and what you had no steps left for.
- After `fix`, also say which problems are fixed, which command you ran, how it ended, and what still fails.

---
name: fixing-bugs
description: Fixes the mechanism behind a bug, not the one case that showed it. Root cause first, then the class of failures, then one fix in the home of the rule, then a test of the whole class. Use for a bug from a test, a review, a user report or a run of a worker.
---

# Fixing a bug

A run shows one case. The bug is a class of cases. A fix for the one case leaves the rest of the class open, and the next run shows the next member. Then the code collects one patch for each member. This skill stops that.

## 1. Reproduce

Find one command that shows the failure: a unit test, a scenario against the scripted model server of `agent/mod.rs` or `golden.rs`, a run of `tests/native.rs`, or a command and its output. Keep the exact output. For a bug from a run, take the input from the session file of the worker (`docs/sessions.md` says where it is and how to read it). If you cannot reproduce the failure, do not fix it. Report what you tried.

## 2. Find the root cause

The root cause is the code or the design that allowed the failure. The line where the error shows is often only the place where it surfaced. Ask these questions:

- Which rule decided wrong? Where does that rule live? Does it live in more than one place?
- Does the code read structured data as text, such as JSON with a regular expression?
- Does the code guess at a format that another part writes? Can that part give a typed result?
- Does a default hide the failure, such as an unknown value that counts as success?
- Is the rule a list of the bad cases, so that each case that the list does not name passes?
- Does the code check a name, while the program uses another object, such as the target of a link?
- Does a function both decide and act, so that no unit test reaches the decision?

Look at the history of the function: `git log -L :<function>:<file>` or `git log -p -S'<name>'`. If it got a fix in recent commits, the mechanism is wrong. Then use fix 1 of step 4, not a further fix.

Write the cause down with file and line, and with the evidence.

## 3. Name the class

Write one sentence: "every input that ... fails". Then list at least three members of the class: the observed case and two others that you construct. Look for other members in these places: quotes and escapes, the order of fields, a missing field and an empty value. Also look at text that is not ASCII, a link, a relative path, two helpers at the same time and a continued session. Then look at a missing setting and its default, an unknown key or name, and a hook that fails or does not answer.

## 4. Choose the fix

Take the first of these that works:

1. Remove the cause. Delete the second copy of a rule. Replace text parsing by a typed result. Replace a string by an enum. Change the data flow so that the bad state cannot exist.
2. Fix the shared code once, in the home of the rule. `AGENTS.md` names the homes.
3. Make the rule fail safe for the whole class. An unknown value leads to the safe state, and the code says so in its output.
4. Add a guard for the whole class at the border where the data comes in.

A fix for the one case is not on this list. Such a fix names a value that you saw: a path, a tool name, a phrase of a model, a model id. Or it adds a branch, a retry or a prompt sentence for one failure. If your fix looks like that, go back to step 2.

A fix for a failure that scratchcrew showed goes into crewhand as a generic mechanism, or into scratchcrew if it concerns the config that scratchcrew writes or the programs of its hooks. It never adds a branch for scratchcrew to crewhand.

A fix removes code before it adds code. If your fix only adds lines, check step 1 again.

## 5. Test the class

Write the test before the fix, and see it fail on its assertion. If the logic of the bug sits in a function that also reads files, starts processes or awaits, move the decision into a pure function first. One table of cases holds the observed case and the other members from step 3. Put it next to the code that owns the rule. Then run the fix, the new test and the tests around it.

If the fix changes what a model sees or what a session records, a golden transcript changes. `.agents/skills/golden-transcripts/SKILL.md` says how to check and update it.

## 6. Check the neighbors

Search for the same pattern in other places: the same regular expression, the same field name, the same kind of guess. Each other place with the same cause is part of this bug. Fix it in the same change, or name it in your report.

## 7. Write it down

The commit message names the cause, the class and the test. The code comment, if one is needed, says why the code is as it is. It does not tell the story of the bug.

## Patterns

| Failure | Fix for the case | Fix for the class |
|---|---|---|
| A model calls a tool by a wrong name | A prompt sentence with the right name of that tool | The answer to any unknown name lists the real tool names. |
| A hook answers with an extra field and the harness lets the call pass | Ignore that one field | The answer is a typed struct with `deny_unknown_fields`, and any answer that does not parse denies the call. |
| A path check misses a path with `..`, then one with a link | Change the check twice | One function decides where a path leads, on the real path, and every tool calls it. Test links, `~`, relative paths and `..`. |
| A setting has a wrong default on one computer | Change the default to fit that computer | Find why the default is wrong for a class of computers, and make the setting explicit in the config. |
| Two lists of one thing disagree | Add the missing entry to one list | Keep one list. The other user reads it. |

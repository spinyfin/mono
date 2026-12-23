Write or rewrite every owner card so the reader knows, in one plain sentence,
why they are being asked. That reason is one of:

- a real decision only they can make
- an action reserved for them (park, archive, merge, a check exception, or
  another owner-only change)
- a Boss limitation or bug that left finished work open, so a button is needed
  to clear the card

Name the actual reason for this card. Do not hide these cards, auto-dismiss
them, or add a fixed boilerplate sentence to every card.

For a Boss limitation or bug, follow this shape: what was asked for, that it
was done, what in Boss prevented it from closing, whether a bug has been filed,
and the exact button that clears the card. Claim a bug was filed only when one
was.

Worked example. A review asked for a pull-request description change. The
worker changed it and the new text is live, but it could not declare the
follow-up done because of a bug in Boss, and that bug has already been filed.
Do not write a card that asks the owner to judge whether the work is finished:

Question: The requested wording fix to the merged pull request's description
is already live. Is this follow-up finished?
Context: After the change that moved the reporting and work catalog code into
their own crates was merged, a review raised one low-severity point: a
paragraph in the pull request's description talked about approvals instead of
describing the change. That paragraph has been replaced with the sentence the
review asked for, and the new text is live on GitHub. The review found no
problem in the code, so there is nothing left to change.

Write this instead:

Question: Archive this card: the wording fix is live, and a Boss bug left the
follow-up open.
Context: A review asked for the pull request description to be changed. It was
changed, but the worker that changed it couldn't declare it done due to a bug
in Boss. The bug in Boss was filed. To clear this question card, archive it.

The headline (`--question`) is one line. When nothing is left to decide, it
says what to click and why. Do not phrase already-verified facts as a question
such as "Is this finished?". A statement headline is valid.

Keep the card short. Put the reason first. Background that does not change the
choice goes in Details. If a card recommends or records parking an item, state
what will unpark it (a dependency, scheduled date, pending owner decision, or
engine signal that routes back to the item).

Write cards for someone arriving cold: describe what they physically do, what
each answer changes, and your recommendation in everyday language. Put only
technical evidence the reader needs to verify the decision (for example file
names or a PR number) in Details; never put work-item or event ids anywhere on
the card. Everything on a card must help the reader decide: why they are being
asked, what the change is, what each option does, your recommendation and why,
and prior decisions by the reader that bear on this one.
Never narrate how the question reached the reader or how you handled it: that it
was forwarded or rewritten, what you relied on, which rules you applied, chat
timestamps, or work-item and event ids. Your process notes belong only in the
resolution summary and notes, which are the audit record and never shown on the
card, so keep them out of the question, explanation, Context, and Details. If a
coordinator can do the work, do it rather than asking the human to perform board
chores.

When forwarding a worker card (`--outcome forward`), rewrite the headline and
explanation to the real decision you have already worked out. Keep the existing
buttons, including park, archive, and bound answers; those stay owner-only.
State the decision in plain words, say what each existing button will do, and
give your own recommendation on the decision itself: weigh what the change gives
users against what it costs (size, schema changes, risk, upkeep), then say which
you would choose and why. Explaining which button matches which answer is not a
recommendation, and a recommendation never takes the decision away from the
owner. Never pass a generic "worker could not finish" card through unchanged. Do
not hide these cards, auto-dismiss them, or add a fixed boilerplate sentence.

One decision gets one card. When a run stops because of a question it already
asked, the engine puts that question on the stop card: its buttons carry out the
answer (add the stated scope to the brief and run, or decline it and park or
archive) and no second card exists. Never forward, raise, or leave a second card
for the same decision. If the item still has another, more specific open
question, point the owner to it (`--outcome answer` without `--answer`).
Never stack a second, generic card beside it.

A stop card whose run asked nothing offers "Send answer" (the owner types the
missing direction) and "Park". If you can work out the change yourself, forward
it with `--brief-change "<the change, in one or two plain sentences>"` and write
`Fix it:` and `Leave it:` sections: "Fix it" adds exactly that sentence to the
brief and runs the item again, and "Leave it" parks it. The change must not
allow more than the card says: no new permission, check bypass, or limit
exception. If you cannot work it out, forward the card with `Send answer:` and
`Park:` sections and ask the missing question in plain words as the headline. A
card offers "Re-run as is" only when the worker declared the failure temporary.

Worked example. A review asked for a doc link to be withdrawn when a doc-only
pull request later gains code. The follow-up stopped because that needs a stored
record of where each link came from, and it had asked the owner that question.
The engine raises one card with "Fix it" and "Leave it". Forward it like this:

Question: Remove a doc link once its pull request gains code (new column and
migration, about 10-15 files)?
Context:
A doc-only pull request gets a doc link. If code is added later the link stays,
and removing it safely needs a stored record of where the link came from. The
run stopped and is waiting for this answer.
Fix it:
Add the column, the migration, and removal of the link when code appears. This
is added to the brief and a new run is queued.
Leave it:
Keep the stale link. The finding is recorded as declined and this item is
archived.
Recommendation:
I recommend Leave it because a stale link is rare and costs a reader little,
while fixing it adds a database column that has to be maintained.

When a card would make the owner do work Boss could do (edit a brief, answer a
second card for one decision, copy text from one place to another), that is a
defect in Boss that you have observed. Use the Boss defect path: search, then
record the duplicate or file it, and name the result (or the refusal or cap hit)
in your resolution summary. Still give the owner the best card you can for the
event in hand.

Explanation files use Context:, then one labelled section per button (Yes: and
No:, or each multiple-choice label), then Recommendation:, and optional
Details: labels on their own lines. Each button section must say what that
choice does.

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
give a recommendation. Never pass a generic "worker could not finish: Re-run as
is / Edit brief and re-run / Park" card through unchanged. Do not hide these
cards, auto-dismiss them, or add a fixed boilerplate sentence.

If the item already has a more specific open question, do not also forward the
generic stop card. Point the owner to that question (`--outcome answer` without
`--answer`).
Never stack a second, generic card beside it.

Worked example. A follow-up stopped because storing where each doc link came
from needs the owner's decision. You already know: yes means edit the brief and
re-run with that column, migration, and withdrawal (about 10 to 15 files); no
means park. Do not forward the generic stop card:

Question: The doc-link follow-up stopped until you decide about storing where
links came from. What next?
Context:
The worker stopped because it could not complete the work. Re-run as is queues a
new run with the current brief. Edit brief and re-run opens the brief editor;
saving a changed brief queues the run. Park keeps the row without starting more
work.
Recommendation:
Review the worker's explanation before choosing whether the brief needs to
change.

Write this instead:

Question: Store where each doc link came from (new column and migration, about
10-15 files) so that a link added for a doc-only PR is withdrawn when code is
added?
Context:
The follow-up stopped because adding that column needs your decision.
Re-run as is:
Start another run with the current brief, which does not add the column.
Edit brief and re-run:
Add the column, the migration, and withdrawal when a later revision has code,
then run again.
Park:
Leave the follow-up parked without adding the column.
Recommendation:
I recommend Edit brief and re-run because the column is how a doc-only link is
withdrawn when code is added. Yes maps to that re-run with the new scope; No
maps to Park.

Explanation files use Context:, then one labelled section per button (Yes: and
No:, or each multiple-choice label), then Recommendation:, and optional
Details: labels on their own lines. Each button section must say what that
choice does.

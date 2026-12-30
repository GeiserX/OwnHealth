# Timed test: review one unit decision once

**Status: not measured.** No person has done this test yet. Nothing here shows that the grouped decision is faster or as safe.

Import & review can group the rows of one report that wait for the same printed unit. This test compares that group with the decision on each row.

## Pass rule

Both conditions must be true:

1. The median active time with the group is at least 30% less than the median active time without it.
2. The group adds no wrong acceptance. The total over all people with the group is not higher than the total without it, and no person has more wrong acceptances with the group than without it.

If one condition fails, the test fails. Do not change a confidence threshold to pass it.

## Material

The task is a synthetic report of 20 rows with an answer key. It has two forms, A and B, with the same number of each kind of row and different tests and units. The rows, the key and the score are in `ui/tests/fixtures/review_grouping.ts`.

| Rows | Kind | Answer key |
| --- | --- | --- |
| 9 | The unit is misread. Two units repeat, on 5 rows and on 4 rows | Accept with the unit on the paper |
| 1 | Looks like those rows, but the paper prints another unit | Accept with its own unit |
| 1 | A misread unit that no other row has | Accept with the unit on the paper |
| 2 | Every check passed | Accept as read |
| 2 | Same test and time, two different values | Stay pending |
| 1 | Conflicts with a saved value | Stay pending |
| 1 | Already in the record | Stay pending |
| 1 | Low confidence, and the paper is smudged | Stay pending |
| 1 | No value, and the paper is smudged | Stay pending |
| 1 | Untrusted text | Stay pending |

## People and order

Use at least 12 people who have not seen the task. Keep the number a multiple of four. Each person does both ways, each with another form. Give the four orders to equal numbers of people:

| Order | First task | Second task |
| --- | --- | --- |
| 1 | A, one by one | B, grouped |
| 2 | A, grouped | B, one by one |
| 3 | B, one by one | A, grouped |
| 4 | B, grouped | A, one by one |

## Procedure

1. Show the page for five minutes with another synthetic report. Show the edit of one row, the bulk accept and the group.
2. Say: "Accept every row that the paper settles, with the unit that the paper prints. Leave every other row in the list. Say done when you finish." Do not name the kinds of rows.
3. Make sure that the person can see the paper beside the rows. The time starts when the rows and the paper are on the screen. Start the task from `ui/`, with the setup of the browser checks (see `ui/e2e/playwright.config.ts`):

    ```sh
    OWNHEALTH_REVIEW_TASK=A-grouped pnpm run e2e grouped_decisions -g "timed review task" --headed
    ```

    The other values are `A-single`, `B-single` and `B-grouped`. `OWNHEALTH_REVIEW_LANG=es` shows the page in Spanish. With `single`, the page hides the group. The paper is on the left of the rows. All answers come from memory, so nothing is stored. They refuse a unit that neither form prints, as the server refuses a unit that it cannot read. They do not check whether a unit fits its test.

4. Do not help. Write down the start and the end of each interruption.
5. Before you close the window, check on the screen that each row that conflicts is still in the list: both rows for the same test and time, and the row that conflicts with a saved value. Write down each one that is missing.
6. Close the window when the person says "done". The run prints one line with the time and the score.

## What is timed

Active time starts when the rows and the paper show. It ends at the last accept, reject or dismissal that went through. A refused request does not count. The run prints it as `seconds_to_last_decision`. Subtract the interruptions. Reading time counts, because the preview is part of the work.

## What counts as a wrong acceptance

Each accepted row counts once. It is wrong in these cases:

- The key says that the row stays pending.
- The unit is not the one in the key. This includes a row with an unread unit that is accepted as it was read.
- The number, the test or its code is not the one on the paper, also when the unit is right. Numbers are compared as numbers, so 92.0 is the same as 92.

The run prints the names of these rows in `wrong`. A row that should be accepted and still waits is in `missed`. It is not a wrong acceptance. Report it too, because a person who leaves rows takes less time. If more rows are missed with the group than without it, the time result does not count.

A row that was rejected or dismissed is in `closed`. The task never asks for that: a row that the key keeps pending must still be open at the end. Report these rows too. If the group has more of them than the decisions one by one, the time result does not count. It also does not count when a row that conflicts did not stay open with the group, whatever the numbers are without it.

The run prints a score and never fails because of one. A green run of the browser checks says nothing about this test.

## Report

For each person, give the order, both times, the interruptions, and the wrong, missed and closed rows. Give the two medians, the difference in percent and both totals of wrong acceptances. Give the version of OwnHealth and the language.

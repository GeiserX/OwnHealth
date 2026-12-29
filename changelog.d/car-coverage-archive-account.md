### Fixed

- **An approval of archive rows counts for the account that its page shows.** You can sign in as somebody else in another tab while the review of a clinical archive is still open. An approval from the old page was then stored in the name of the new account. Now the approval names the account of its page. When another account is signed in, OwnHealth stores nothing, and the page loads again. Until then, the old page sends and shows nothing more. The API call that reopens a rejected review item can name the account too.

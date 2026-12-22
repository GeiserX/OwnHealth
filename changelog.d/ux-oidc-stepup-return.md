### Fixed

- **An identity-provider step-up comes back to the page that asked for it.** It used to land on the home page. Now the page says the step-up is done, so you can repeat the action there. It says so only when your session confirms the step-up, not because the address says it. A failed step-up comes back to the same page and says why, also when you cancel at the provider or the provider refuses the sign-in. This also works for a page address that ends in a `#` section.

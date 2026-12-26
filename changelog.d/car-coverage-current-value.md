### Fixed

- **The card of a changed value shows the earlier result as it is stored now.** Import and review showed the value that the earlier report prints, also when a person had corrected it by hand. The card now shows the stored number and says that it was corrected by hand.
- **A refused changed value now says why.** When the earlier result has changed since the card was made, OwnHealth does not replace it. The page said so in technical English. It now says, in your language, that the saved result has changed and that you should look at it first.
- **API:** the payload of an `amended_report` review item now has `old_value`, the earlier result as it is stored now, and `old_corrected`, which is true when a person gave that result another value than its report prints. Accepting a changed value whose earlier result has a newer version answers 409 `earlier_result_changed`. The code was `conflict` before.

### Fixed

- **The card of a changed value shows the earlier result as it is stored now.** Import and review showed the value that the earlier report prints, also when a person had corrected it by hand. The card now shows the stored number and says that it was corrected by hand.
- **API:** the payload of an `amended_report` review item now has `old_value`, the earlier result as it is stored now, and `old_corrected`, which is true when a person gave that result another value than its report prints.

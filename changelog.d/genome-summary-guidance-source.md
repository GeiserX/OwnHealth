### Fixed

- A genome row of the doctor summary names the source of its drug names too. They can come from another genome file than the result, so `src` of the row is now a list of one or two sources instead of one text. The access log lists that file as well (#591).

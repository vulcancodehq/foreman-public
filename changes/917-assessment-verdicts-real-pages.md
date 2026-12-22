# fix(pair): let visual assessment reach verdicts when reviewer output is sound

## What changed

`qa-assess` accepts measurement evidence beside cited screenshots in coverage and discrepancies, lists the pinned check's inspection names in the reviewer input, opens no replay session when every request is refused, separates non-blocking reviewer `notes` from blocking limitations, tells the reviewer the approved design is authoritative, segments tall reviewer crops into 1024-pixel pieces within the 16-crop cap while keeping a crop for every changed area and allows each reviewer call five minutes.

## Why

In the first supervised pilot calibration run every assessment was inconclusive even though the reviewer found real drift: valid findings that also cited the text measurement were dropped, inspection names had to be guessed, informational remarks blocked verdicts and tall pages were reviewed downscaled.

## Decisions

`notes` is optional in `qa-assessment.schema.json`, so stored results stay valid. Measurements keep the merged difference boxes; only reviewer crops are segmented. Inspection options come from the pinned check, loaded before the first reviewer call.

# Changelog

## 0.1.2

- Save keeps the photo's tags, caption, camera data (date, camera, place), colour profile, XMP,
  IPTC and comments, for JPEG and also for PNG, TIFF, WebP and HEIC photos. Export and Save As do
  the same. Previews of the unedited picture are left out.
- Revert keeps tags and captions, also for photos that are not JPEG. For photos saved with an
  earlier version it brings back the tags and caption of the original.
- A kept original is matched to its photo by content. When another photo has the same name,
  Revert leaves that photo alone and Save keeps an original of its own for it.
- Pictures that have to make room, including a file replaced with Save As, go to the folder
  `older` inside `.casapicoriginals`.
- The photo stays in its place at every moment of a Save. When a step fails, the photo is as it
  was and the message says why.
- A photo without a camera date keeps its file date when it is saved or tagged.
- A kept original that cannot be opened is not put over the photo. When it opens but was changed
  on the disk, Revert first keeps a copy of the photo.
- Stars, edits and tags stay with a photo that was renamed by capitals alone outside CasaPic.
- Notes left by a photo that is away are kept when another photo takes its name.

Originals kept by 0.1.0 and 0.1.1 go on working.

## 0.1.1

- Photos, kept originals and notes stay safe when a file is damaged, in use or in the way.

## 0.1.0

- First public version.

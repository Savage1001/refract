Inter Variable is the unmodified TrueType file from Google Fonts commit `e1d6480102fed30739fead0faee463101f892c8f`. Its font version `4.001;git-66647c0bb` is retained in the bundled family. [Source](https://github.com/google/fonts/tree/e1d6480102fed30739fead0faee463101f892c8f/ofl/inter)

Windows and Linux load `Refract-Inter.ttc`. It contains the weights used by the app, with optical size fixed to the source font’s default of 14. GPUI 0.2.2 on Linux selects a static face by weight, so it needs separate faces to render those weights. The collection uses its own family name to avoid a collision with system-installed Inter. macOS uses its system UI font.

The Regular Italic and Bold Italic faces shear the corresponding upright outlines by one quarter. The italic faces keep the upright advances.

To regenerate the collection, run `python3 ../../scripts/regen_inter_ttc.py` from this directory with FontTools 4.66.1 installed.

Both files are available under the [SIL Open Font License](../../resources/fonts/Inter-OFL.txt).

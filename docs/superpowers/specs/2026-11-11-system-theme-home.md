# System appearance and a quieter Home

The owner requested that Wiri match Windows theme/colors and make Home sleeker
after seeing the installed native Settings window. This authorizes the following
focused UI refinement and an installed update; configuration and startup remain
unchanged unless the owner edits them.

## Direction

Use Windows' app light/dark preference and current accent. The verified laptop
is in dark mode. High contrast takes priority. Follow Windows' quiet surfaces:
light canvas `#f3f3f3`, white surface, `#1a1a1a` text; dark canvas `#202020`,
surface `#2b2b2b`, `#f5f5f5` text, `#b8b8b8` secondary text. Accent is read from
Windows rather than chosen by Wiri. Keep Segoe UI, a 28px page title, 14px body
and 12px secondary text. Maintain native tab, focus, labels and control semantics.

Home is a control surface for the manager: one status area with Start/Stop and
startup, direct links into the three common configuration pages, and a short
effective shortcut guide. Remove the large config-path block and oversized
reference box; Diagnostics keeps detailed paths and the full shortcut reference
remains on Input. Left alignment, fewer competing borders and compact spacing
matter more than decorative cards or motion.

```
Navigation     Home
               Control Wiri and tune your workspace.

               Wiri is stopped / running
               Current state and one clear next action
               [ Start Wiri ] [ Stop Wiri ]
               [ ] Start when I sign in

               [ Layout ] [ Shortcuts ] [ Application rules ]

               Your shortcuts                   [ All shortcuts ]
               Small effective shortcut reference

               Status                      Revert   Save changes
```

## Implementation and checks

1. Theme module reads preference, accent and high contrast, with palette/conversion
   tests. Use supported Win32/DWM APIs, no registry writes or ordinal hacks.
2. Theme the title bar, background, navigation, buttons, fields and lists. Follow
   appearance notifications while retaining drafts, selection and scroll.
3. Refine Home while keeping lifecycle IDs/contracts and invalid-config behavior.
4. Exercise actual native controls, system/forced light/forced dark captures and
   compact/high-DPI bounds. Check repaint retains drafts and both close paths.
5. Review, build matching ARM64 binaries, repeat private-desktop qualification,
   then gracefully close/reopen only Settings and repair the installed package.
   Respect its unsaved-changes question. Preserve config, PATH/startup and recovery
   data; never start tiling as an upgrade side effect.

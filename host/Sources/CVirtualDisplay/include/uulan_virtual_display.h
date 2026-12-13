// A virtual display for the Mac host (VirtualScreen.swift), via CoreGraphics' private
// CGVirtualDisplay classes. They're looked up at run time, so a macOS without them only makes
// uulan_vd_create return NULL.
#ifndef UULAN_VIRTUAL_DISPLAY_H
#define UULAN_VIRTUAL_DISPLAY_H

#include <stdbool.h>
#include <stdint.h>

/// Makes a display of `pixel_w` x `pixel_h` pixels at `hz`, looking like half that size if
/// `hidpi`. Returns a handle for uulan_vd_destroy and sets *display_id and *actual_hz (if
/// non-NULL, the refresh rate that succeeded after 240 -> 144 -> 120 -> 60 fallback); NULL if it can't
/// be made. The display comes online asynchronously. macOS remembers a display's arrangement and
/// resolution by vendor and serial: a different `serial` per size/rate keeps it from bringing back
/// another mode's.
void *uulan_vd_create(const char *name, uint32_t pixel_w, uint32_t pixel_h, bool hidpi, uint32_t hz,
                      uint32_t vendor, uint32_t serial, uint32_t *display_id, uint32_t *actual_hz);

/// Removes the display.
void uulan_vd_destroy(void *handle);

#endif

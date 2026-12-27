// SPDX-License-Identifier: MIT
#include "overlay.h"

class OneDriveOverlay final : public OneDrive::Overlay {
    Q_OBJECT
    Q_PLUGIN_METADATA(IID "org.kde.overlayicon.onedrivefuse")
};

#include "overlay.moc"

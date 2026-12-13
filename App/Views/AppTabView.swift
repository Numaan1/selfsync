// SPDX-License-Identifier: GPL-2.0-or-later
//
// Main TabView: Library, Add, Playlists (placeholder), Settings.
// Hidden "Dev" tab shown only after tapping the build-version label
// in Settings 7 times (@AppStorage); a Settings switch hides it again.

import SwiftUI

struct AppTabView: View {
    @AppStorage("showDevTab") private var showDevTab = false

    var body: some View {
        TabView {
            LibraryView()
                .tabItem {
                    Image(systemName: "music.note.list")
                    Text("Library")
                }

            AddView()
                .tabItem {
                    Image(systemName: "plus.music.note")
                    Text("Add")
                }

            PlaylistsView()
                .tabItem {
                    Image(systemName: "text.badge.plus")
                    Text("Playlists")
                }

            SettingsView()
                .tabItem {
                    Image(systemName: "gear")
                    Text("Settings")
                }

            if showDevTab {
                DevView()
                    .tabItem {
                        Image(systemName: "hammer")
                        Text("Dev")
                    }
            }
        }
    }
}

/// Playlists placeholder ("Coming soon").
struct PlaylistsView: View {
    var body: some View {
        ContentUnavailableView(
            "Playlists",
            systemImage: "text.badge.plus",
            description: Text("Coming soon.")
        )
    }
}

{
  inputs = {
    loader.url = "git+https://github.com/TizenForge/loader.git?rev=ab74544f03dca8b0429d00cc4f97be12747dcb90";
    platform = {
      url = "git+https://github.com/TizenForge/platform.git?rev=3e8e9476e19b751b40b8432822f8c0d52c5f6534";
      inputs.loader.follows = "loader";
      inputs.nixpkgs.follows = "loader/nixpkgs";
    };
  };

  outputs = { loader, platform, ... }:
    let
      runtime = import ./tizen/runtime {
        inherit loader;
        pkgs = loader.inputs.nixpkgs.legacyPackages.x86_64-linux;
      };
      tv = loader.lib.nativeApp {
        workspace = ./.;
        package = "plex-offline-tv";
        inherit platform;
        prefix = "app.plexoffline";
        id = "tv";
        name = "Plex Offline";
        icon = ./tizen/icon.png;
        # The workflow stamps the manifest and release tag together. Local
        # development builds have a zero patch and may have no published tag.
        repository = "https://github.com/Danielv123/plex-offline";
        tag = if builtins.pathExists ./release-tag then builtins.readFile ./release-tag
              else "unpublished development build";
        license = builtins.toFile "Plex-Offline-NOTICE" ''
          Plex Offline for Samsung TV.
          No additional license to the Plex Offline sources is granted here.
          The TizenForge loader and platform are licensed under GPL-3.0-only.
          See TizenForge-GPL-3.0.txt and THIRD-PARTY.txt in this folder.
          Source revisions are pinned in tizen/flake.lock and tizen/Cargo.lock.
          https://github.com/TizenForge/loader
          https://github.com/TizenForge/platform
        '';
        licenses."TizenForge-GPL-3.0.txt" = "${loader.outPath}/LICENSE";
        licenses."video" = "${runtime}/notices";
        extraFiles = [ { source = "${runtime}/runtime"; target = "res/app/video"; } ];
        privileges = [ "internet" "externalstorage" "network.get" "appmanager.launch" ];
        # The Nix cargo hook forces host pkg-config even for bundled SQLite.
        # Restore rusqlite's bundled build for the TV cross compiler.
        env.preBuild = "export LIBSQLITE3_SYS_USE_PKG_CONFIG=0";
      };
    in {
      packages.x86_64-linux.default = tv;
      packages.x86_64-linux.video-runtime = runtime;
      devShells.x86_64-linux.default = loader.devShells.x86_64-linux.default.overrideAttrs (_: {
        TV_TEST_HOST = "${loader.outPath}/crates/tizenforge-loader/tests/host.c";
      });
      checks.x86_64-linux = tv.checks;
    };
}

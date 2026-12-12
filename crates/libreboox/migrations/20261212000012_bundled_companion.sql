-- The companion APK now ships inside the release bundle (`[app] companion_apk`); nothing is uploaded
-- any more. Previously uploaded APKs are dropped; their files in `<data_dir>/apks/` are deleted at
-- start (`tablet_apps::remove_uploaded`).
DROP TABLE tablet_app;

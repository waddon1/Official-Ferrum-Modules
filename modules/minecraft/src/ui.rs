//! Declarative screens rendered by Ferrum Core.
//!
//! Core authorises actions declared by `action`, `modpack_card`, and
//! `data_list` row actions. The installed library uses per-card actions.

use serde_json::{json, Value};

pub const NO_INSTANCE: &str = "Choose an instance";
pub const NO_MOD: &str = "Choose a mod";

pub fn describe(module_id: &str, featured_nodes: Vec<Value>) -> Value {
    let input = |id: &str, label: &str, placeholder: &str| json!({"type": "text_input", "id": id, "label": label, "placeholder": placeholder});

    let browse = json!({"id": "browse", "title": "Browse modpacks", "nodes": [
        {"type": "group", "id": "browse-modrinth", "label": "Modrinth", "children": [
            input("modrinth-query", "Search", "Cobblemon, performance, tech…"),
            {"type": "action", "id": "browse-modrinth-search", "label": "Search Modrinth", "action": {"method": "minecraft.modpacks.search_modrinth", "params": {"query": {"$input": "modrinth-query"}}}},
            {"type": "data_list", "id": "browse-modrinth-results", "key": "browse-modrinth-search", "collection": "results",
             "primary_field": "title", "subtitle_field": "description", "secondary_fields": ["downloads", "project_url"], "versions_field": "versions", "default_version_field": "default_version", "row_action_label": "Install natively",
             "row_action": {"method": "minecraft.instances.install.modrinth", "params": {"project_slug": {"$item": "slug"}, "instance_name": {"$item": "title"}, "selected_version": {"$selected_version": true}}}}
        ]},
        {"type":"group","id":"browse-curseforge","label":"CurseForge modpacks","children":[
            input("curseforge-query","Search","Create, Better Minecraft, SkyFactory…"),
            {"type":"action","id":"browse-curseforge-search","label":"Search CurseForge","action":{"method":"minecraft.modpacks.search_curseforge","params":{"query":{"$input":"curseforge-query"}}}},
            {"type":"data_list","id":"browse-curseforge-results","key":"browse-curseforge-search","collection":"results","primary_field":"title","subtitle_field":"description","secondary_fields":["downloads","project_url"],"versions_field":"versions","default_version_field":"default_version","row_action_label":"Install natively","row_action":{"method":"minecraft.instances.install.curseforge","params":{"project_id":{"$item":"project_id"},"file_id":{"$selected_version":true},"instance_name":{"$item":"title"}}}}
        ]},
        {"type":"group","id":"browse-local-mrpack","label":"Install a local Modrinth pack","children":[
            input("local-mrpack-archive","MRPack archive path","/path/to/modpack.mrpack"),
            input("local-mrpack-instance-name","Instance name","Choose a name for this instance"),
            {"type":"action","id":"local-mrpack-install","label":"Install local MRPack natively","action":{"method":"minecraft.instances.install.mrpack","params":{"archive_path":{"$input":"local-mrpack-archive"},"instance_name":{"$input":"local-mrpack-instance-name"}}}},
            {"type":"status","id":"local-mrpack-install-status","key":"local-mrpack-install"}
        ]},
        {"type":"group","id":"browse-local-curseforge","label":"Install a local CurseForge pack","children":[
            input("local-curseforge-archive","CurseForge ZIP path","/path/to/curseforge-pack.zip"),
            input("local-curseforge-instance-name","Instance name","Choose a name for this instance"),
            {"type":"action","id":"local-curseforge-install","label":"Install local CurseForge ZIP natively","action":{"method":"minecraft.instances.install.curseforge_archive","params":{"archive_path":{"$input":"local-curseforge-archive"},"instance_name":{"$input":"local-curseforge-instance-name"}}}},
            {"type":"status","id":"local-curseforge-install-status","key":"local-curseforge-install"}
        ]}
    ]});

    let instance_mods = json!({"id":"instance-content","title":"Manage Content","nodes":[
        {"type":"text","id":"native-content-intro","text":"Manage mods, resource packs and shaders in Ferrum-native instances. All operations are performed directly on the selected instance."},
        input("native-content-instance-name","Instance name","Exact name from the Instances screen"),
        {"type":"group","id":"native-content-mods","label":"Mods","children":[
            {"type":"action","id":"native-content-check-updates","label":"Check for mod updates","action":{"method":"minecraft.instances.native.content.updates.check","params":{"instance_name":{"$input":"native-content-instance-name"}}}},
            {"type":"status","id":"native-content-check-updates-status","key":"native-content-check-updates"},
            {"type":"data_list","id":"native-content-update-results","key":"native-content-check-updates","collection":"updates","primary_field":"latest_version_name","subtitle_field":"file_path","secondary_fields":["provider","project_id","current_version_id","latest_version_id"],"row_action_label":"Apply update","row_action":{"method":"minecraft.instances.native.content.update","params":{"instance_name":{"$input":"native-content-instance-name"},"provider":{"$item":"provider"},"project_id":{"$item":"project_id"},"version_id":{"$item":"latest_version_id"}}}},
            input("native-content-mod-query","Search mods","Sodium, JEI, Create…"),
            {"type":"action","id":"native-content-search-modrinth","label":"Search Modrinth mods","action":{"method":"minecraft.instances.native.content.search","params":{"instance_name":{"$input":"native-content-instance-name"},"provider":"modrinth","query":{"$input":"native-content-mod-query"}}}},
            {"type":"status","id":"native-content-search-modrinth-status","key":"native-content-search-modrinth"},
            {"type":"data_list","id":"native-content-modrinth-results","key":"native-content-search-modrinth","collection":"results","primary_field":"title","subtitle_field":"description","secondary_fields":["downloads","project_url"],"versions_field":"versions","default_version_field":"default_version","row_action_label":"Install mod","row_action":{"method":"minecraft.instances.native.content.install","params":{"instance_name":{"$input":"native-content-instance-name"},"provider":"modrinth","project_id":{"$item":"project_id"},"version_id":{"$selected_version":true}}}},
            {"type":"action","id":"native-content-search-curseforge","label":"Search CurseForge mods","action":{"method":"minecraft.instances.native.content.search","params":{"instance_name":{"$input":"native-content-instance-name"},"provider":"curseforge","query":{"$input":"native-content-mod-query"}}}},
            {"type":"status","id":"native-content-search-curseforge-status","key":"native-content-search-curseforge"},
            {"type":"data_list","id":"native-content-curseforge-results","key":"native-content-search-curseforge","collection":"results","primary_field":"title","subtitle_field":"description","secondary_fields":["downloads","project_url"],"versions_field":"versions","default_version_field":"default_version","row_action_label":"Install mod","row_action":{"method":"minecraft.instances.native.content.install","params":{"instance_name":{"$input":"native-content-instance-name"},"provider":"curseforge","project_id":{"$item":"project_id"},"version_id":{"$selected_version":true}}}},
            {"type":"action","id":"native-content-list-mods","label":"Refresh mods","action":{"method":"minecraft.instances.native.content.list","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"mods"}}},
            {"type":"status","id":"native-content-list-mods-status","key":"native-content-list-mods"},
            {"type":"data_list","id":"native-content-mod-list","key":"native-content-list-mods","collection":"items","primary_field":"file_name","secondary_fields":["enabled","managed","pinned","size","file_path"],"row_actions":[
                {"label":"Enable","action":{"method":"minecraft.instances.native.content.toggle","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"mods","file_path":{"$item":"file_path"},"enabled":true}}},
                {"label":"Disable","action":{"method":"minecraft.instances.native.content.toggle","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"mods","file_path":{"$item":"file_path"},"enabled":false}}},
                {"label":"Pin updates","action":{"method":"minecraft.instances.native.content.pin","params":{"instance_name":{"$input":"native-content-instance-name"},"provider":{"$item":"provider"},"project_id":{"$item":"project_id"},"pinned":true}}},
                {"label":"Unpin updates","action":{"method":"minecraft.instances.native.content.pin","params":{"instance_name":{"$input":"native-content-instance-name"},"provider":{"$item":"provider"},"project_id":{"$item":"project_id"},"pinned":false}}},
                {"label":"Remove","action":{"method":"minecraft.instances.native.content.remove","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"mods","file_path":{"$item":"file_path"}}}}
            ],"refresh_action":{"method":"minecraft.instances.native.content.list","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"mods"}}}
        ]},
        {"type":"group","id":"native-content-resourcepacks","label":"Resource Packs","children":[
            {"type":"action","id":"native-content-list-resourcepacks","label":"Refresh resource packs","action":{"method":"minecraft.instances.native.content.list","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"resourcepacks"}}},
            {"type":"status","id":"native-content-list-resourcepacks-status","key":"native-content-list-resourcepacks"},
            {"type":"data_list","id":"native-content-resourcepack-list","key":"native-content-list-resourcepacks","collection":"items","primary_field":"file_name","secondary_fields":["enabled","size","file_path"],"row_actions":[
                {"label":"Enable","action":{"method":"minecraft.instances.native.content.toggle","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"resourcepacks","file_path":{"$item":"file_path"},"enabled":true}}},
                {"label":"Disable","action":{"method":"minecraft.instances.native.content.toggle","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"resourcepacks","file_path":{"$item":"file_path"},"enabled":false}}},
                {"label":"Remove","action":{"method":"minecraft.instances.native.content.remove","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"resourcepacks","file_path":{"$item":"file_path"}}}}
            ],"refresh_action":{"method":"minecraft.instances.native.content.list","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"resourcepacks"}}}
        ]},
        {"type":"group","id":"native-content-shaderpacks","label":"Shader Packs","children":[
            {"type":"action","id":"native-content-list-shaderpacks","label":"Refresh shader packs","action":{"method":"minecraft.instances.native.content.list","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"shaderpacks"}}},
            {"type":"status","id":"native-content-list-shaderpacks-status","key":"native-content-list-shaderpacks"},
            {"type":"data_list","id":"native-content-shaderpack-list","key":"native-content-list-shaderpacks","collection":"items","primary_field":"file_name","secondary_fields":["enabled","size","file_path"],"row_actions":[
                {"label":"Enable","action":{"method":"minecraft.instances.native.content.toggle","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"shaderpacks","file_path":{"$item":"file_path"},"enabled":true}}},
                {"label":"Disable","action":{"method":"minecraft.instances.native.content.toggle","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"shaderpacks","file_path":{"$item":"file_path"},"enabled":false}}},
                {"label":"Remove","action":{"method":"minecraft.instances.native.content.remove","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"shaderpacks","file_path":{"$item":"file_path"}}}}
            ],"refresh_action":{"method":"minecraft.instances.native.content.list","params":{"instance_name":{"$input":"native-content-instance-name"},"content_type":"shaderpacks"}}}
        ]}
    ]});
    let native_instances = json!({"id":"native-instances","title":"Instances","nodes":[
        {"type":"text","id":"native-instances-intro","text":"Instances installed by Ferrum's native Rust engine. Modrinth and CurseForge packs use the same instance registry."},
        {"type":"action","id":"native-instance-list","label":"Refresh instances","action":{"method":"minecraft.instances.native.list","params":{}}},
        {"type":"status","id":"native-instance-list-status","key":"native-instance-list"},
        {"type":"action","id":"native-instance-process-status","label":"Check running games","action":{"method":"minecraft.instances.native.status","params":{}}},
        {"type":"status","id":"native-instance-process-status-result","key":"native-instance-process-status"},
        {"type":"data_list","id":"native-instance-results","key":"native-instance-list","collection":"instances","primary_field":"name","subtitle_field":"pack_name","secondary_fields":["pack_version","mc_version","loader","loader_version","source_provider"],"row_actions":[{"label":"Play","action":{"method":"minecraft.instances.native.launch","params":{"instance_name":{"$item":"directory_name"}}}},{"label":"Stop","action":{"method":"minecraft.instances.native.stop","params":{"instance_name":{"$item":"directory_name"}}}},{"label":"Inspect","action":{"method":"minecraft.instances.native.inspect","params":{"name":{"$item":"directory_name"}}}}],"refresh_action":{"method":"minecraft.instances.native.list","params":{}}},
        {"type":"group","id":"native-instance-launch-settings","label":"Instance launch settings","children":[
            input("native-instance-settings-name","Instance name","Exact instance directory name"),
            {"type":"action","id":"native-instance-settings-load","label":"Load launch settings","action":{"method":"minecraft.instances.native.settings.get","params":{"name":{"$input":"native-instance-settings-name"}}}},
            {"type":"status","id":"native-instance-settings-load-status","key":"native-instance-settings-load"},
            input("native-instance-memory-mb","Maximum memory (MB)","Blank keeps current value"),
            input("native-instance-min-memory-mb","Initial memory (MB)","Blank keeps current value; must not exceed maximum memory"),
            input("native-instance-java-path","Java executable path","Blank uses Ferrum-managed Java"),
            input("native-instance-jvm-args","Additional JVM arguments","Optional; blank clears custom arguments"),
            input("native-instance-game-args","Additional game arguments","Optional; blank clears custom arguments"),
            {"type":"action","id":"native-instance-settings-save","label":"Save instance launch settings","action":{"method":"minecraft.instances.native.settings.update","params":{"name":{"$input":"native-instance-settings-name"},"memory_mb":{"$input":"native-instance-memory-mb"},"min_memory_mb":{"$input":"native-instance-min-memory-mb"},"java_path":{"$input":"native-instance-java-path"},"jvm_args":{"$input":"native-instance-jvm-args"},"game_args":{"$input":"native-instance-game-args"}}}},
            {"type":"status","id":"native-instance-settings-save-status","key":"native-instance-settings-save"}
        ]},
        {"type":"group","id":"native-pack-update","label":"Modpack updates","children":[
            input("native-pack-update-instance-name","Instance name","Exact native instance name"),
            {"type":"action","id":"native-pack-update-check","label":"Check for modpack update","action":{"method":"minecraft.instances.native.modpack.update.check","params":{"instance_name":{"$input":"native-pack-update-instance-name"}}}},
            {"type":"status","id":"native-pack-update-check-status","key":"native-pack-update-check"},
            {"type":"data_list","id":"native-pack-update-results","key":"native-pack-update-check","collection":"updates","primary_field":"latest_version","subtitle_field":"current_version_id","secondary_fields":["provider","project_id","latest_version_id","minecraft_version","loader","latest_minecraft_versions","latest_loaders","latest_mod_loader_type","managed_file_count"],"row_action_label":"Apply update","row_action":{"method":"minecraft.instances.native.modpack.update.apply","params":{"instance_name":{"$item":"instance_name"},"version_id":{"$item":"latest_version_id"}}}}
        ]},
        {"type":"text_input","id":"native-instance-source-name","label":"Existing instance name","placeholder":"Exact instance name"},
        {"type":"text_input","id":"native-instance-new-name","label":"New instance name","placeholder":"New name"},
        {"type":"action","id":"native-instance-rename","label":"Rename instance","action":{"method":"minecraft.instances.native.rename","params":{"old_name":{"$input":"native-instance-source-name"},"new_name":{"$input":"native-instance-new-name"}}}},
        {"type":"status","id":"native-instance-rename-status","key":"native-instance-rename"},
        {"type":"action","id":"native-instance-duplicate","label":"Duplicate instance","action":{"method":"minecraft.instances.native.duplicate","params":{"source_name":{"$input":"native-instance-source-name"},"new_name":{"$input":"native-instance-new-name"}}}},
        {"type":"status","id":"native-instance-duplicate-status","key":"native-instance-duplicate"},
        {"type":"action","id":"native-instance-delete","label":"Delete instance","action":{"method":"minecraft.instances.native.delete","params":{"name":{"$input":"native-instance-source-name"}}}},
        {"type":"status","id":"native-instance-delete-status","key":"native-instance-delete"}
    ]});
    let mut screens = vec![json!({"id": "featured", "title": "Featured", "nodes": featured_nodes}), browse, native_instances, instance_mods];
    let Value::Array(studio_and_settings) = json!([
                        {
                            "id": "modpack-studio-coming-soon",
                            "title": "Modpack Studio",
                            "nodes": [
                                { "type": "text", "id": "studio-coming-soon-heading", "text": "Coming Soon" },
                                { "type": "text", "id": "studio-coming-soon-description", "text": "Modpack Studio is temporarily unavailable while we focus on reliable modpack installation and gameplay. Your projects and Studio functionality have not been removed." }
                            ]
                        },
                        {
                            "id": "settings",
                            "title": "Settings",
                            "nodes": [
                                { "type": "text", "id": "minecraft-settings-intro", "text": "Minecraft-specific account and service settings are managed by this module. Credentials are stored in your operating system's secure credential store." },
                                { "type": "text", "id": "preferences-heading", "text": "Game preferences" },
                                { "type": "text", "id": "instance-directory-heading", "text": "Instance installation location" },
                                { "type": "text", "id": "instance-directory-help", "text": "Choose where new Minecraft instances and modpacks are installed. Existing instances are not moved when this location changes. The default is the Minecraft module data folder." },
                                { "type": "folder_picker", "id": "minecraft-instance-directory", "label": "Instance installation directory", "placeholder": "Choose a folder for Minecraft instances…" },
                                { "type": "action", "id": "load-minecraft-preferences", "label": "Load current preferences", "action": { "method": "minecraft.settings.preferences.get", "params": {} } },
                                { "type": "text_input", "id": "default-memory-gb", "label": "Default memory (GB)", "placeholder": "Blank keeps current" },
                                { "type": "select", "id": "offline-mode", "label": "Offline mode", "options": ["keep current", "false", "true"], "default": "keep current" },
                                { "type": "text_input", "id": "offline-player-name", "label": "Offline player name", "placeholder": "Blank keeps current" },
                                { "type": "select", "id": "sandbox-mode", "label": "Sandbox game process", "options": ["keep current", "false", "true"], "default": "keep current" },
                                { "type": "action", "id": "save-minecraft-preferences", "label": "Save Minecraft preferences", "action": { "method": "minecraft.settings.preferences.update", "params": { "memory_gb": { "$input": "default-memory-gb" }, "offline": { "$input": "offline-mode" }, "offline_name": { "$input": "offline-player-name" }, "sandbox": { "$input": "sandbox-mode" }, "native_instance_directory": { "$input": "minecraft-instance-directory" } } } },
                                { "type": "status", "id": "preferences-loaded", "key": "load-minecraft-preferences" },
                                { "type": "status", "id": "preferences-saved", "key": "save-minecraft-preferences" },
                                { "type": "text", "id": "curseforge-settings-heading", "text": "CurseForge API access" },
                                { "type": "text_input", "id": "curseforge-api-key", "label": "CurseForge API key", "placeholder": "Paste your CurseForge API key", "secret": true },
                                { "type": "action", "id": "curseforge-save-key", "label": "Save API key securely", "action": { "method": "minecraft.settings.curseforge.save", "params": { "api_key": { "$input": "curseforge-api-key" } } } },
                                { "type": "action", "id": "curseforge-remove-key", "label": "Remove saved API key", "action": { "method": "minecraft.settings.curseforge.remove", "params": {} } },
                                { "type": "status", "id": "curseforge-save-result", "key": "curseforge-save-key" },
                                { "type": "status", "id": "curseforge-remove-result", "key": "curseforge-remove-key" },
                                { "type": "text", "id": "minecraft-settings-note", "text": "Microsoft sign-in, skin uploads, cape management and the rotating 3D skin preview are available under Account & Skins." }
                            ]
                        },
                        {
                            "id": "account",
                            "title": "Account & Skins",
                            "nodes": [
                                { "type": "text", "id": "account-intro", "text": "Connect your Microsoft account to manage your Minecraft: Java Edition profile and skin." },
                                { "type": "action", "id": "account-status", "label": "Refresh account status", "action": { "method": "minecraft.account.status", "params": {} } },
                                { "type": "dialog", "id": "microsoft-sign-in-dialog", "label": "Sign in with Microsoft", "children": [
                                    { "type": "text", "id": "microsoft-sign-in-intro", "text": "Press Start, then scan the QR code with your phone and approve the sign-in. Ferrum continues checking Microsoft approval in the background." },
                                    { "type": "action", "id": "microsoft-sign-in", "label": "Start Microsoft sign-in", "action": { "method": "minecraft.account.begin_login", "params": {} } },
                                    { "type": "status", "id": "account-sign-in-result", "key": "microsoft-sign-in" },
                                    { "type": "text", "id": "microsoft-sign-in-waiting", "text": "Ferrum completes sign-in automatically after approval. Press Refresh account status to confirm that your Minecraft account is connected." }
                                ] },
                                { "type": "action", "id": "microsoft-sign-out", "label": "Sign out", "action": { "method": "minecraft.account.logout", "params": {} } },
                                { "type": "status", "id": "account-status-result", "key": "account-status" },
                                { "type": "status", "id": "account-sign-out-result", "key": "microsoft-sign-out" },
                                { "type": "group", "id": "skin-preview-section", "label": "Current appearance", "children": [
                                    { "type": "action", "id": "skin-preview-assets", "label": "Refresh skin preview", "action": { "method": "minecraft.skin.preview_assets", "params": {} } },
                                    { "type": "avatar_preview", "id": "rotating-player-preview", "key": "skin-preview-assets" },
                                    { "type": "status", "id": "skin-upload-result", "key": "skin-upload" },
                                    { "type": "status", "id": "skin-reset-result", "key": "skin-reset" }
                                ] },
                                { "type": "group", "id": "skin-library-section", "label": "Skin library", "children": [
                                    { "type": "text", "id": "skin-library-help", "text": "Import skins by image URL or Minecraft username, then select a preview to upload it." },
                                    { "type": "text_input", "id": "skin-library-url", "label": "Skin image URL", "placeholder": "https://example.com/skin.png" },
                                    { "type": "text_input", "id": "skin-library-url-name", "label": "Name for imported skin", "placeholder": "My skin" },
                                    { "type": "action", "id": "skin-library-import-url", "label": "Import skin from URL", "action": { "method": "minecraft.skin.library.import_url", "params": { "url": { "$input": "skin-library-url" }, "name": { "$input": "skin-library-url-name" } } } },
                                    { "type": "text_input", "id": "skin-library-username", "label": "Minecraft username", "placeholder": "Player name" },
                                    { "type": "action", "id": "skin-library-import-username", "label": "Import skin by username", "action": { "method": "minecraft.skin.library.import_username", "params": { "username": { "$input": "skin-library-username" } } } },
                                    { "type": "action", "id": "skin-library-list", "label": "Refresh skin library", "action": { "method": "minecraft.skin.library.list", "params": {} } },
                                    { "type": "data_list", "id": "skin-library-items", "key": "skin-library-list", "collection": "skins", "primary_field": "name", "secondary_fields": [], "image_field": "preview_png_base64", "refresh_action": { "method": "minecraft.skin.library.list", "params": {} }, "row_action_label": "Use this skin", "row_action": { "method": "minecraft.skin.upload", "params": { "path": { "$item": "path" }, "model": "CLASSIC" } } },
                                    { "type": "status", "id": "skin-library-url-result", "key": "skin-library-import-url" },
                                    { "type": "status", "id": "skin-library-username-result", "key": "skin-library-import-username" }
                                ] },
                                { "type": "group", "id": "skin-upload-section", "label": "Upload a skin file", "children": [
                                    { "type": "text_input", "id": "skin-file-path", "label": "PNG skin file path", "placeholder": "/path/to/skin.png" },
                                    { "type": "select", "id": "skin-model", "label": "Player model", "options": ["CLASSIC", "SLIM"], "default": "CLASSIC" },
                                    { "type": "action", "id": "skin-upload", "label": "Upload skin", "action": { "method": "minecraft.skin.upload", "params": { "path": { "$input": "skin-file-path" }, "model": { "$input": "skin-model" } } } },
                                    { "type": "action", "id": "skin-reset", "label": "Reset active skin", "action": { "method": "minecraft.skin.reset", "params": {} } }
                                ] },
                                { "type": "group", "id": "cape-wardrobe-section", "label": "Cape wardrobe", "children": [
                                    { "type": "text", "id": "cape-instructions", "text": "Your available capes appear below with previews. Select Equip on the cape you want to wear." },
                                    { "type": "action", "id": "cape-profile", "label": "Refresh available capes", "action": { "method": "minecraft.skin.profile", "params": {} } },
                                    { "type": "data_list", "id": "cape-list", "key": "cape-profile", "collection": "capes", "primary_field": "alias", "secondary_fields": ["state"], "image_field": "preview_png_base64", "refresh_action": { "method": "minecraft.skin.profile", "params": {} }, "row_action_label": "Equip cape", "row_action": { "method": "minecraft.skin.set_cape", "params": { "cape_id": { "$item": "id" } } } },
                                    { "type": "action", "id": "cape-remove", "label": "Remove active cape", "action": { "method": "minecraft.skin.remove_cape", "params": {} } },
                                    { "type": "status", "id": "cape-remove-result", "key": "cape-remove" }
                                ] }
                            ]
                        }
    ]) else { unreachable!("array literal") };
    screens.extend(studio_and_settings);
    json!({"schema_version": 1, "module_id": module_id, "screens": screens})
}

/// Lists to reload after a method changes what they show.
pub fn refreshed_by(method: &str, params: &Value) -> Option<&'static str> {
    match method {
        "minecraft.instances.install.modrinth" | "minecraft.instances.install.curseforge"
        | "minecraft.instances.install.vanilla" | "minecraft.instances.install.mrpack"
        | "minecraft.instances.install.curseforge_archive"
        | "minecraft.instances.native.rename" | "minecraft.instances.native.duplicate"
        | "minecraft.instances.native.delete" => Some("native-instance-list"),
        "minecraft.instances.native.content.install" | "minecraft.instances.native.content.remove"
        | "minecraft.instances.native.content.toggle" => match params.get("content_type").and_then(Value::as_str) {
            Some("mods") => Some("native-content-list-mods"),
            Some("resourcepacks") => Some("native-content-list-resourcepacks"),
            Some("shaderpacks") => Some("native-content-list-shaderpacks"),
            _ => None,
        },
        "minecraft.instances.native.content.update" => Some("native-content-check-updates"),
        "minecraft.instances.native.content.pin" => Some("native-content-list-mods"),
        "minecraft.instances.native.settings.update" => Some("native-instance-list"),
        "minecraft.instances.native.modpack.update.apply" => Some("native-instance-list"),
        "fme.mods.add" | "fme.mods.remove" | "fme.mods.set_policy" => Some("studio-fme-refresh-inventory"),
        "minecraft.skin.library.import_url" | "minecraft.skin.library.import_username" => Some("skin-library-list"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn walk<'a>(value: &'a Value, out: &mut Vec<&'a Value>) {
        match value {
            Value::Array(items) => items.iter().for_each(|item| walk(item, out)),
            Value::Object(object) => { out.push(value); object.values().for_each(|item| walk(item, out)); }
            _ => {}
        }
    }

    #[test]
    fn module_ui_does_not_duplicate_the_core_modpack_library() {
        let ui = describe("test", Vec::new());
        let screens = ui["screens"].as_array().expect("module screens");
        assert!(!screens.iter().any(|screen| screen["id"] == "instances"),
            "installed modpack inventory belongs to Ferrum Core's Modpacks page");
        assert!(screens.iter().any(|screen| screen["id"] == "instance-content"),
            "Minecraft-specific native content management remains available");
        assert!(screens.iter().any(|screen| screen["id"] == "settings"));
        assert!(screens.iter().any(|screen| screen["id"] == "account"));

        let manifest: Value = serde_json::from_str(include_str!("../module.json")).unwrap();
        let permitted: HashSet<&str> = manifest["rpc_permissions"].as_array().unwrap()
            .iter().filter_map(|rule| rule["method"].as_str()).collect();
        let mut nodes = Vec::new();
        walk(&ui, &mut nodes);
        let manager = screens.iter().find(|screen| screen["id"] == "instance-content")
            .expect("native content manager screen");
        let manager_text = manager.to_string();
        for method in [
            "minecraft.instances.native.content.list",
            "minecraft.instances.native.content.toggle",
            "minecraft.instances.native.content.remove",
            "minecraft.instances.native.content.search",
            "minecraft.instances.native.content.install",
            "minecraft.instances.native.content.updates.check",
            "minecraft.instances.native.content.update",
            "minecraft.instances.native.content.pin",
        ] {
            assert!(manager_text.contains(method), "native content manager must expose {method}");
            assert!(permitted.contains(method), "Core must permit {method}");
        }
        for node_id in [
            "native-content-instance-name", "native-content-check-updates",
            "native-content-update-results", "native-content-list-mods",
            "native-content-mod-list", "native-content-search-modrinth",
            "native-content-modrinth-results", "native-content-search-curseforge",
            "native-content-curseforge-results", "native-content-list-resourcepacks",
            "native-content-resourcepack-list", "native-content-list-shaderpacks",
            "native-content-shaderpack-list",
        ] {
            assert!(manager_text.contains(node_id), "native content manager must include {node_id}");
        }

        let browse = screens.iter().find(|screen| screen["id"] == "browse")
            .expect("native modpack browse screen");
        let browse_text = browse.to_string();
        for method in [
            "minecraft.instances.install.mrpack",
            "minecraft.instances.install.curseforge_archive",
        ] {
            assert!(browse_text.contains(method), "browse screen must expose {method}");
            assert!(permitted.contains(method), "missing module permission for {method}");
        }
        assert_eq!(refreshed_by("minecraft.instances.install.mrpack", &json!({})), Some("native-instance-list"));
        assert_eq!(refreshed_by("minecraft.instances.install.curseforge_archive", &json!({})), Some("native-instance-list"));

        let mut ids = HashSet::new();
        for node in &nodes {
            if let Some(id) = node.get("id").and_then(Value::as_str) {
                assert!(ids.insert(id), "duplicate id {id}");
            }
            if let Some(method) = node.pointer("/action/method").and_then(Value::as_str) {
                assert!(permitted.contains(method), "{method} is not in module.json");
            }
            if let Some(refresh) = node.get("refresh_action") {
                assert!(nodes.iter().any(|other| other["type"] == "action"
                    && &other["action"] == refresh),
                    "refresh_action has no matching button");
            }
        }
        assert_eq!(refreshed_by("minecraft.instances.native.content.install", &json!({"content_type":"mods"})),
            Some("native-content-list-mods"));
        assert_eq!(refreshed_by("minecraft.instances.native.content.remove", &json!({"content_type":"mods"})),
            Some("native-content-list-mods"));
        assert_eq!(refreshed_by("minecraft.instances.native.content.toggle", &json!({"content_type":"mods"})),
            Some("native-content-list-mods"));
        for (content_type, expected) in [
            ("mods", "native-content-list-mods"),
            ("resourcepacks", "native-content-list-resourcepacks"),
            ("shaderpacks", "native-content-list-shaderpacks"),
        ] {
            for method in [
                "minecraft.instances.native.content.install",
                "minecraft.instances.native.content.remove",
                "minecraft.instances.native.content.toggle",
            ] {
                assert_eq!(
                    refreshed_by(method, &json!({"content_type": content_type})),
                    Some(expected),
                    "{method} must refresh the {content_type} list"
                );
            }
        }
        assert_eq!(
            refreshed_by("minecraft.instances.native.content.install", &json!({"content_type":"unknown"})),
            None
        );
    }

    #[test]
    fn native_instance_library_uses_only_declared_native_routes() {
        let ui = describe("io.github.waddon1.minecraft", Vec::new());
        let screens = ui["screens"].as_array().expect("module screens");
        let library = screens.iter().find(|screen| screen["id"] == "native-instances")
            .expect("native instance library screen");
        let library_text = library.to_string();
        for node_id in [
            "native-pack-update-instance-name",
            "native-pack-update-check",
            "native-pack-update-results",
            "native-instance-settings-name",
            "native-instance-settings-load",
            "native-instance-memory-mb",
            "native-instance-min-memory-mb",
            "native-instance-java-path",
            "native-instance-jvm-args",
            "native-instance-game-args",
            "native-instance-settings-save",
        ] {
            assert!(library_text.contains(node_id), "native instance library must include {node_id}");
        }
        for method in [
            "minecraft.instances.native.list",
            "minecraft.instances.native.inspect",
            "minecraft.instances.native.rename",
            "minecraft.instances.native.duplicate",
            "minecraft.instances.native.delete",
            "minecraft.instances.native.launch",
            "minecraft.instances.native.stop",
            "minecraft.instances.native.status",
            "minecraft.instances.native.modpack.update.check",
            "minecraft.instances.native.modpack.update.apply",
            "minecraft.instances.native.settings.get",
            "minecraft.instances.native.settings.update",
        ] {
            assert!(library_text.contains(method), "native library must expose {method}");
        }
        let manifest: Value = serde_json::from_str(include_str!("../module.json")).unwrap();
        let permitted: HashSet<&str> = manifest["rpc_permissions"].as_array().unwrap()
            .iter().filter_map(|rule| rule["method"].as_str()).collect();
        for method in [
            "minecraft.instances.native.list",
            "minecraft.instances.native.inspect",
            "minecraft.instances.native.rename",
            "minecraft.instances.native.duplicate",
            "minecraft.instances.native.delete",
            "minecraft.instances.install.modrinth",
            "minecraft.instances.install.curseforge",
            "minecraft.instances.install.vanilla",
            "minecraft.instances.native.launch",
            "minecraft.instances.native.stop",
            "minecraft.instances.native.status",
            "minecraft.instances.native.modpack.update.check",
            "minecraft.instances.native.modpack.update.apply",
            "minecraft.instances.native.settings.get",
            "minecraft.instances.native.settings.update",
            "minecraft.modpacks.search_curseforge",
        ] {
            assert!(permitted.contains(method), "missing permission declaration for {method}");
        }
        assert_eq!(refreshed_by("minecraft.instances.install.modrinth", &json!({})), Some("native-instance-list"));
        assert_eq!(refreshed_by("minecraft.instances.install.curseforge", &json!({})), Some("native-instance-list"));
        assert_eq!(refreshed_by("minecraft.instances.install.vanilla", &json!({})), Some("native-instance-list"));
        assert_eq!(refreshed_by("minecraft.instances.native.modpack.update.apply", &json!({})), Some("native-instance-list"));
    }

    #[test]
    fn native_content_screen_uses_only_declared_native_routes() {
        let ui = describe("io.github.waddon1.minecraft", Vec::new());
        let screens = ui["screens"].as_array().expect("module screens");
        let content = screens.iter().find(|screen| screen["id"] == "instance-content")
            .expect("native content screen");
        let content_text = content.to_string();
        let methods = [
            "minecraft.instances.native.content.list",
            "minecraft.instances.native.content.toggle",
            "minecraft.instances.native.content.remove",
        ];
        for method in methods {
            assert!(content_text.contains(method), "native content UI must expose {method}");
        }
        let manifest: Value = serde_json::from_str(include_str!("../module.json")).unwrap();
        let permitted: HashSet<&str> = manifest["rpc_permissions"].as_array().unwrap()
            .iter().filter_map(|rule| rule["method"].as_str()).collect();
        for method in methods {
            assert!(permitted.contains(method), "missing permission declaration for {method}");
        }
    }

    #[test]
    fn modpack_studio_is_gated_by_the_module_ui() {
        let ui = describe("io.github.waddon1.minecraft", Vec::new());
        let screens = ui["screens"].as_array().expect("module screens");
        let studio = screens.iter().find(|screen| screen["id"] == "modpack-studio-coming-soon")
            .expect("Coming Soon screen");
        assert_eq!(studio["title"], "Modpack Studio");
        let studio_text = studio.to_string();
        assert!(studio_text.contains("Coming Soon"));
        assert!(studio_text.contains("temporarily unavailable"));
        assert!(!screens.iter().any(|screen| matches!(
            screen["id"].as_str(),
            Some("modpack-project" | "modpack-mods" | "modpack-import-export")
        )));
        assert!(!screens.iter().any(|screen| screen["id"] == "instances"));
        assert!(screens.iter().any(|screen| screen["id"] == "settings"));
        assert!(screens.iter().any(|screen| screen["id"] == "account"));
    }

}

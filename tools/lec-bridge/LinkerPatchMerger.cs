using System.Globalization;
using System.Security.Cryptography;
using System.Text.Json;
using LegendaryExplorerCore.Coalesced;
using LegendaryExplorerCore.Compression;
using LegendaryExplorerCore.GameFilesystem;
using LegendaryExplorerCore.Misc;
using LegendaryExplorerCore.Packages;
using LegendaryExplorerCore.Packages.NetIndexing;
using LegendaryExplorerCore.Unreal;

internal static class LinkerPatchMerger
{
    private const string ManifestDirectory = "LinkerPatches";
    private const string ManifestExtension = ".m3lp";
    private const string OutputDirectory = "LinkerPatches";
    private const string OutputCookedDirectory = "CookedPCConsole";
    private const string PackagePrefix = "Patch_";
    private const string IndexFileName = "Default_LinkerPatches.bin";
    private const string BuildRecordFileName = "_m3linkerpatches.json";
    private const double RequiredFeatureLevel = 10.0;
    private const string IndexAssetSource = @"..\..\biogame\config\bioengine.ini";

    private sealed record PendingOriginalValidation(
        string OriginalObject,
        string PatchClassName,
        string PatchObjectPath,
        string Dlc,
        string ManifestFile,
        string OriginalPackageHint);

    private sealed class OverrideRecord
    {
        public string dlc { get; init; } = "";
        public string modName { get; init; } = "";
        public string manifestFile { get; init; } = "";
        public string patchDescription { get; init; }
    }

    private sealed class RedirectRecord
    {
        public string originalObject { get; init; } = "";
        public string patchObject { get; init; } = "";
        public string patchPackageFile { get; init; } = "";
        public string sourceDLC { get; init; } = "";
        public string sourceModName { get; init; }
        public string manifestFile { get; init; } = "";
        public string manifestDescription { get; init; }
        public string patchDescription { get; init; }
        public List<OverrideRecord> overridden { get; } = new();
    }

    private sealed class PendingRedirect
    {
        public RedirectRecord Record { get; init; } = new();
        public string SourcePackagePath { get; init; } = "";
    }

    public static void Run(string targetRoot, string gameRoot, string oodleCache)
    {
        var root = Path.GetFullPath(targetRoot);
        if (!Directory.Exists(root) || (File.GetAttributes(root) & FileAttributes.ReparsePoint) != 0)
            throw new InvalidDataException("LMP target root must be an existing, non-linked directory.");

        EnsureNoReparsePoints(root);
        var game = Path.GetFullPath(gameRoot);
        if (!Directory.Exists(game) || (File.GetAttributes(game) & FileAttributes.ReparsePoint) != 0)
            throw new InvalidDataException("Original LE3 source root must be an existing, non-linked directory.");
        Directory.CreateDirectory(oodleCache);
        if (!OodleHelper.EnsureOodleDll(game, oodleCache))
            throw new InvalidOperationException("LEC could not locate oo2core_8_win64.dll. Check the selected original LE3 installation.");

        MEPackageHandler.Initialize();
        var outputRoot = Path.Combine(root, "BioGame", OutputDirectory);
        try
        {
            RunCore(root, outputRoot);
        }
        catch
        {
            DeleteOutput(outputRoot);
            throw;
        }
    }

    private static void RunCore(string root, string outputRoot)
    {
        var dlcRoot = Path.Combine(root, "BioGame", "DLC");
        var loadedFiles = MELoadedFiles.GetFilesLoadedInGame(MEGame.LMP, gameRootOverride: root);

        // GetDLCNamesInMountOrder is the upstream LEC implementation used by
        // ME3Tweaks. It preserves low-to-high mount precedence for redirects.
        var dlcNames = MELoadedDLC.GetDLCNamesInMountOrder(MEGame.LMP, root);
        var winners = new Dictionary<string, PendingRedirect>(StringComparer.OrdinalIgnoreCase);
        var sourceRecords = new List<object>();
        var sourceManifestCount = 0;
        var originalValidations = new List<PendingOriginalValidation>();

        foreach (var dlc in dlcNames)
        {
            if (dlc.Equals("DLC_MOD_M3_MERGE", StringComparison.OrdinalIgnoreCase))
                continue;
            if (!IsSafeDlcFolderName(dlc))
                throw new InvalidDataException($"Unsafe LMP DLC folder name: {dlc}");

            var dlcPath = Path.Combine(dlcRoot, dlc);
            var featureLevel = ReadFeatureLevel(dlcPath, out var modName);
            if (featureLevel < RequiredFeatureLevel)
                continue;

            var manifestDirectory = Path.Combine(dlcPath, ManifestDirectory);
            if (!Directory.Exists(manifestDirectory))
                continue;

            var manifests = Directory.EnumerateFiles(manifestDirectory, "*", SearchOption.TopDirectoryOnly)
                .Where(path => Path.GetExtension(path).Equals(ManifestExtension, StringComparison.OrdinalIgnoreCase))
                .OrderBy(path => Path.GetFileName(path), StringComparer.OrdinalIgnoreCase)
                .ToList();

            var dlcOriginals = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            var openedPackages = new Dictionary<string, IMEPackage>(StringComparer.OrdinalIgnoreCase);
            try
            {
                foreach (var manifestPath in manifests)
                {
                    sourceManifestCount++;
                    var manifestFile = Path.GetFileName(manifestPath);
                    // Store the same platform-native relative path format as ME3Tweaks'
                    // LinkerPatchBuildRecord so existing staleness readers compare it correctly.
                    var manifestRelativePath = Path.Combine(ManifestDirectory, manifestFile);
                    sourceRecords.Add(new
                    {
                        dlc,
                        manifestRelPath = manifestRelativePath,
                        md5 = ComputeMd5(manifestPath)
                    });

                    using var document = JsonDocument.Parse(File.ReadAllBytes(manifestPath), new JsonDocumentOptions
                    {
                        AllowTrailingCommas = false,
                        CommentHandling = JsonCommentHandling.Disallow,
                        MaxDepth = 32
                    });
                    var manifest = document.RootElement;
                    var manifestGame = GetOptionalString(manifest, "game");
                    if (!string.Equals(manifestGame, "LMP", StringComparison.OrdinalIgnoreCase))
                        throw new InvalidDataException($"Linker-patch manifest {dlc}/{manifestFile} declares game '{manifestGame ?? "(missing)"}', expected LMP.");

                    var manifestDescription = GetOptionalString(manifest, "description");
                    if (!manifest.TryGetProperty("patches", out var patchArray) || patchArray.ValueKind == JsonValueKind.Null)
                        continue;
                    if (patchArray.ValueKind != JsonValueKind.Array)
                        throw new InvalidDataException($"Linker-patch manifest {dlc}/{manifestFile} has a non-array patches field.");

                    var patchIndex = 0;
                    foreach (var entry in patchArray.EnumerateArray())
                    {
                        patchIndex++;
                        var original = GetOptionalString(entry, "originalObject")?.Trim();
                        var packageFile = GetOptionalString(entry, "patchPackage")?.Trim();
                        if (string.IsNullOrWhiteSpace(original) || string.IsNullOrWhiteSpace(packageFile)
                            || original.Contains('"') || original.Split('.').Any(string.IsNullOrWhiteSpace))
                        {
                            throw new InvalidDataException($"Invalid linker-patch entry {patchIndex} in {dlc}/{manifestFile}.");
                        }
                        if (IsLevelObjectPath(original))
                            throw new InvalidDataException($"Linker patch {original} in {dlc}/{manifestFile} targets a level object, which is not supported.");
                        if (!IsValidPatchPackageName(packageFile))
                            throw new InvalidDataException($"Linker patch package '{packageFile}' in {dlc}/{manifestFile} must be a simple filename starting with Patch_ and ending in .pcc.");

                        if (dlcOriginals.TryGetValue(original, out var firstManifest))
                            throw new InvalidDataException($"DLC {dlc} declares linker patch {original} more than once ({firstManifest} and {manifestFile}).");
                        dlcOriginals[original] = manifestFile;

                        var packagePath = Path.Combine(manifestDirectory, packageFile);
                        var package = OpenPatchPackage(dlc, manifestFile, packageFile, packagePath, openedPackages);
                        var patchExport = package.Exports.FirstOrDefault(export =>
                            export.InstancedFullPath.Equals(original, StringComparison.OrdinalIgnoreCase));
                        if (patchExport is null)
                            throw new InvalidDataException($"Patch package {packageFile} in {dlc} does not contain {original}.");

                        originalValidations.Add(new PendingOriginalValidation(
                            original,
                            patchExport.ClassName,
                            packageFile + ": " + patchExport.InstancedFullPath,
                            dlc,
                            manifestFile,
                            Path.GetFileName(GetOptionalString(entry, "originalPackage")?.Trim() ?? "")));

                        var patchName = GetOutputPackageName(dlc, packageFile);
                        var pending = new PendingRedirect
                        {
                            SourcePackagePath = packagePath,
                            Record = new RedirectRecord
                            {
                                originalObject = original,
                                patchObject = patchName,
                                patchPackageFile = packageFile,
                                sourceDLC = dlc,
                                sourceModName = modName,
                                manifestFile = manifestFile,
                                manifestDescription = manifestDescription,
                                patchDescription = GetOptionalString(entry, "description")
                            }
                        };

                        if (winners.TryGetValue(original, out var existing))
                        {
                            pending.Record.overridden.AddRange(existing.Record.overridden);
                            pending.Record.overridden.Add(new OverrideRecord
                            {
                                dlc = existing.Record.sourceDLC,
                                modName = existing.Record.sourceModName,
                                manifestFile = existing.Record.manifestFile,
                                patchDescription = existing.Record.patchDescription
                            });
                        }
                        winners[original] = pending;
                    }
                }
            }
            finally
            {
                foreach (var package in openedPackages.Values)
                    package.Dispose();
            }
        }

        if (sourceManifestCount == 0)
        {
            DeleteOutput(outputRoot);
            Console.WriteLine("FERRUM_LINKER_PATCH_FILES=[]");
            return;
        }

        ValidateOriginalsAgainstGame(loadedFiles, originalValidations);

        // Only a patch package that still has a winning redirect is copied.
        var outputPackages = new Dictionary<string, (string SourcePath, string Dlc)>(StringComparer.OrdinalIgnoreCase);
        foreach (var winner in winners.Values)
        {
            var outputFile = winner.Record.patchObject + ".pcc";
            if (outputPackages.TryGetValue(outputFile, out var existingOutput))
            {
                if (!existingOutput.SourcePath.Equals(winner.SourcePackagePath, StringComparison.OrdinalIgnoreCase))
                    throw new InvalidDataException($"Linker-patch output filename {outputFile} collides between DLC {existingOutput.Dlc} and {winner.Record.sourceDLC}.");
                continue;
            }
            if (loadedFiles.TryGetValue(outputFile, out var existingGameFile))
                throw new InvalidDataException($"Linker-patch output {outputFile} from {winner.Record.sourceDLC} collides with a package already loaded by the game ({existingGameFile}).");
            outputPackages[outputFile] = (winner.SourcePackagePath, winner.Record.sourceDLC);
        }

        DeleteOutput(outputRoot);
        var writtenFiles = new List<string>();
        var redirects = winners.Values.Select(winner => winner.Record)
            .OrderBy(record => record.originalObject, StringComparer.OrdinalIgnoreCase)
            .ToList();

        if (redirects.Count > 0)
        {
            var cookedPath = Path.Combine(outputRoot, OutputCookedDirectory);
            Directory.CreateDirectory(cookedPath);
            foreach (var outputPackage in outputPackages)
            {
                var outputPath = Path.Combine(cookedPath, outputPackage.Key);
                File.Copy(outputPackage.Value.SourcePath, outputPath, overwrite: false);
                writtenFiles.Add(ToRelativeGamePath(outputPath, root));
            }

            var indexPath = Path.Combine(cookedPath, IndexFileName);
            File.WriteAllBytes(indexPath, BuildIndex(redirects));
            writtenFiles.Add(ToRelativeGamePath(indexPath, root));
        }
        else
        {
            // Manifests with no redirects still need a build record so future
            // installations can distinguish a completed empty merge.
            Directory.CreateDirectory(outputRoot);
        }

        var buildRecordPath = Path.Combine(outputRoot, BuildRecordFileName);
        var buildRecord = new
        {
            buildTime = DateTime.UtcNow,
            sourceManifests = sourceRecords,
            redirects
        };
        File.WriteAllText(buildRecordPath, JsonSerializer.Serialize(buildRecord, new JsonSerializerOptions { WriteIndented = true }));
        writtenFiles.Add(ToRelativeGamePath(buildRecordPath, root));

        Console.WriteLine("FERRUM_LINKER_PATCH_FILES=" + JsonSerializer.Serialize(writtenFiles));
    }

    private static IMEPackage OpenPatchPackage(
        string dlc,
        string manifestFile,
        string packageFile,
        string packagePath,
        Dictionary<string, IMEPackage> openedPackages)
    {
        if (openedPackages.TryGetValue(packagePath, out var existing))
            return existing;
        if (!File.Exists(packagePath))
            throw new FileNotFoundException($"Linker-patch package {packageFile} was not found in {dlc}/{ManifestDirectory} ({manifestFile}).", packagePath);

        var metadata = File.GetAttributes(packagePath);
        if ((metadata & FileAttributes.ReparsePoint) != 0)
            throw new InvalidDataException($"Linker-patch package is a reparse point: {packagePath}");

        IMEPackage package;
        try
        {
            package = MEPackageHandler.OpenMEPackage(packagePath, forceLoadFromDisk: true);
        }
        catch (Exception exception)
        {
            throw new InvalidDataException($"Could not open linker-patch package {packageFile} in {dlc}: {exception.Message}", exception);
        }

        try
        {
            if (package.Game != MEGame.LMP)
                throw new InvalidDataException($"Linker-patch package {packageFile} in {dlc} is for {package.Game}, not LMP.");
            if (!package.Flags.HasFlag(UnrealFlags.EPackageFlags.Cooked))
                throw new InvalidDataException($"Linker-patch package {packageFile} in {dlc} is not marked as cooked.");
            if (package is not MEPackage mePackage)
                throw new InvalidDataException($"Linker-patch package {packageFile} in {dlc} has an unsupported package implementation.");

            var netObjectCount = mePackage.Gen0NetworkedObjectCount;
            if (netObjectCount > 0)
                throw new InvalidDataException($"Linker-patch package {packageFile} in {dlc} declares {netObjectCount} network object(s); patch packages must be inert to networking.");

            var networkedExport = package.Exports.FirstOrDefault(export =>
                export.NetIndex >= 0 && !NetIndexKeys.IsForcedExportRoot(export));
            if (networkedExport is not null)
                throw new InvalidDataException($"Linker-patch package {packageFile} in {dlc} contains {networkedExport.InstancedFullPath}, which has NetIndex {networkedExport.NetIndex}.");

            var patchImport = package.Imports.FirstOrDefault(import =>
                import.idxLink == 0 && import.ObjectName.Instanced.StartsWith(PackagePrefix, StringComparison.Ordinal));
            if (patchImport is not null)
                throw new InvalidDataException($"Linker-patch package {packageFile} in {dlc} imports {patchImport.InstancedFullPath}, which is inside a linker-patch package.");

            openedPackages.Add(packagePath, package);
            return package;
        }
        catch
        {
            package.Dispose();
            throw;
        }
    }

    private static void ValidateOriginalsAgainstGame(
        CaseInsensitiveDictionary<string> loadedFiles,
        List<PendingOriginalValidation> validations)
    {
        var originalClasses = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        var levelOriginals = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var unresolved = new HashSet<string>(validations.Select(item => item.OriginalObject), StringComparer.OrdinalIgnoreCase);
        var scannedFiles = new HashSet<string>(StringComparer.OrdinalIgnoreCase);

        void ScanFile(string filePath)
        {
            if (unresolved.Count == 0 || !scannedFiles.Add(filePath))
                return;
            using var package = MEPackageHandler.UnsafePartialLoad(filePath, _ => false);
            foreach (var export in package.Exports)
            {
                var memoryPath = export.MemoryFullPath;
                if (!unresolved.Remove(memoryPath))
                    continue;
                originalClasses[memoryPath] = export.ClassName;
                if (IsInLevel(export))
                    levelOriginals.Add(memoryPath);
                if (unresolved.Count == 0)
                    return;
            }
        }

        foreach (var validation in validations.Where(item => !string.IsNullOrWhiteSpace(item.OriginalPackageHint)))
        {
            if (unresolved.Contains(validation.OriginalObject)
                && loadedFiles.TryGetValue(validation.OriginalPackageHint, out var hintPath))
                ScanFile(hintPath);
        }

        foreach (var original in unresolved.ToList())
        {
            var separator = original.IndexOf('.');
            var firstSegment = separator >= 0 ? original[..separator] : original;
            if (loadedFiles.TryGetValue(firstSegment + ".pcc", out var filePath))
                ScanFile(filePath);
        }

        if (unresolved.Count > 0)
        {
            var files = loadedFiles.Values
                .Where(path => path.EndsWith(".pcc", StringComparison.OrdinalIgnoreCase))
                .OrderBy(path => Path.GetFileName(path).StartsWith("Startup", StringComparison.OrdinalIgnoreCase) ? 0 : 1)
                .ToList();
            foreach (var filePath in files)
            {
                if (unresolved.Count == 0)
                    break;
                ScanFile(filePath);
            }
        }

        foreach (var validation in validations)
        {
            if (!originalClasses.TryGetValue(validation.OriginalObject, out var originalClass))
            {
                if (!string.IsNullOrWhiteSpace(validation.OriginalPackageHint)
                    && !loadedFiles.ContainsKey(validation.OriginalPackageHint))
                    continue;
                throw new InvalidDataException($"Original object {validation.OriginalObject} from {validation.Dlc}/{validation.ManifestFile} could not be found in the game files.");
            }
            if (levelOriginals.Contains(validation.OriginalObject))
                throw new InvalidDataException($"Original object {validation.OriginalObject} from {validation.Dlc}/{validation.ManifestFile} is part of a level and cannot be linker patched.");
            if (!originalClass.Equals(validation.PatchClassName, StringComparison.OrdinalIgnoreCase))
                throw new InvalidDataException($"Original object {validation.OriginalObject} has class {originalClass}, but {validation.PatchObjectPath} has class {validation.PatchClassName}.");
        }
    }

    private static bool IsInLevel(IEntry entry)
    {
        for (var current = entry; current is not null; current = current.Parent)
        {
            if (current.ClassName is "World" or "Level")
                return true;
        }
        return false;
    }

    private static byte[] BuildIndex(IEnumerable<RedirectRecord> redirects)
    {
        var asset = new CoalesceAsset("bioengine.ini") { Source = IndexAssetSource };
        var section = asset.GetOrAddSection("linkerpatchobjects");
        foreach (var redirect in redirects)
        {
            var value = $"(OriginalObject=\"{redirect.originalObject}\",PatchObject=\"{redirect.patchObject}\")";
            section.AddEntry(new CoalesceProperty("redirects", new CoalesceValue(value, CoalesceParseAction.AddUnique)));
        }
        using var compiled = CoalescedConverter.CompileFromMemory(new Dictionary<string, string>
        {
            ["BioEngine.xml"] = asset.ToXmlString()
        });
        return compiled.ToArray();
    }

    private static double ReadFeatureLevel(string dlcPath, out string modName)
    {
        modName = null;
        var metadataPath = Path.Combine(dlcPath, "_metacmm.txt");
        if (!File.Exists(metadataPath))
            return 0;
        var lines = File.ReadAllLines(metadataPath);
        if (lines.Length > 0)
            modName = lines[0].Trim();

        const string tag = "[MDFEATURELEVEL]";
        foreach (var line in lines)
        {
            var index = line.IndexOf(tag, StringComparison.OrdinalIgnoreCase);
            if (index < 0)
                continue;
            var value = line[(index + tag.Length)..].Trim();
            if (double.TryParse(value, NumberStyles.Float, CultureInfo.InvariantCulture, out var featureLevel)
                || double.TryParse(value, NumberStyles.Float, CultureInfo.CurrentCulture, out featureLevel))
                return featureLevel;
        }
        return 0.0;
    }

    private static string GetOutputPackageName(string dlc, string patchPackageFile)
    {
        var name = Path.GetFileNameWithoutExtension(patchPackageFile);
        return PackagePrefix + dlc + "_" + name[PackagePrefix.Length..];
    }

    private static bool IsValidPatchPackageName(string packageFile)
    {
        if (string.IsNullOrWhiteSpace(packageFile) || packageFile.Contains('/')
            || packageFile.Contains('\\') || packageFile.Contains(':'))
            return false;
        return packageFile.StartsWith(PackagePrefix, StringComparison.Ordinal)
            && packageFile.EndsWith(".pcc", StringComparison.OrdinalIgnoreCase)
            && packageFile.Length > PackagePrefix.Length + 4;
    }

    private static bool IsLevelObjectPath(string objectPath) =>
        objectPath.Split('.').Any(segment => segment.Equals("TheWorld", StringComparison.OrdinalIgnoreCase));

    private static bool IsSafeDlcFolderName(string name) =>
        name.StartsWith("DLC_", StringComparison.OrdinalIgnoreCase)
        && !name.Contains('/')
        && !name.Contains('\\')
        && !name.Contains(':')
        && !name.Contains('"');

    private static string GetOptionalString(JsonElement element, string propertyName)
    {
        if (element.ValueKind != JsonValueKind.Object
            || !element.TryGetProperty(propertyName, out var property)
            || property.ValueKind != JsonValueKind.String)
            return null;
        return property.GetString();
    }

    private static string ComputeMd5(string path)
    {
        using var stream = File.OpenRead(path);
        return Convert.ToHexString(MD5.HashData(stream)).ToLowerInvariant();
    }

    private static string ToRelativeGamePath(string path, string root) =>
        Path.GetRelativePath(root, path).Replace(Path.DirectorySeparatorChar, '/');

    private static void EnsureNoReparsePoints(string root)
    {
        var pending = new Stack<string>();
        pending.Push(root);
        while (pending.Count > 0)
        {
            var directory = pending.Pop();
            foreach (var entry in Directory.EnumerateFileSystemEntries(directory))
            {
                var attributes = File.GetAttributes(entry);
                if ((attributes & FileAttributes.ReparsePoint) != 0)
                    throw new InvalidDataException($"LMP target contains a reparse point: {entry}");
                if ((attributes & FileAttributes.Directory) != 0)
                    pending.Push(entry);
            }
        }
    }

    private static void DeleteOutput(string outputRoot)
    {
        if (Directory.Exists(outputRoot))
            Directory.Delete(outputRoot, recursive: true);
    }
}

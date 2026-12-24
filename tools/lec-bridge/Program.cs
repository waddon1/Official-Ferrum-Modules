using System.Globalization;
using System.Text;
using System.Xml;
using LegendaryExplorerCore.Compression;
using LegendaryExplorerCore.Packages;
using LegendaryExplorerCore.TLK;
using LegendaryExplorerCore.TLK.ME2ME3;
using LegendaryExplorerCore.Unreal;
using System.Xml.Linq;

internal static class Program
{
    private static int Main(string[] args)
    {
        try
        {
            var options = Parse(args);
            var command = options.Remove("command", out var value) ? value : throw new ArgumentException("Missing command.");
            if (command == "autotoc")
            {
                RunMilanAutoToc(Required(options, "target-root"));
                Console.WriteLine("OK TOC");
                return 0;
            }
            if (command == "linker-patch-merge")
            {
                LinkerPatchMerger.Run(
                    Required(options, "target-root"),
                    Required(options, "game-root"),
                    Required(options, "oodle-cache"));
                return 0;
            }
            if (command == "vdb2-verify")
            {
                RunVdb2Verify(Required(options, "input"));
                return 0;
            }
            if (command == "md5t-verify")
            {
                RunMd5tVerify(Required(options, "input"));
                return 0;
            }

            var inputPath = Required(options, "input");
            var outputPath = Required(options, "output");

            if (command == "tlk-decode")
            {
                var compressed = File.ReadAllBytes(inputPath);
                using var tlkStream = new MemoryStream(compressed, writable: false);
                var tlk = new ME2ME3TalkFile(tlkStream, "delta.tlk");
                WriteOutput(outputPath, SerializeTlkXml(tlk));
                return 0;
            }

            if (command == "tlk-encode")
            {
                var xmlBytes = File.ReadAllBytes(inputPath);
                using var xmlStream = new MemoryStream(xmlBytes, writable: false);
                var document = XDocument.Load(xmlStream, LoadOptions.PreserveWhitespace);
                if (document.Root?.Name != "tlkFile")
                    throw new InvalidDataException("Invalid TLK delta XML root.");
                var entries = document.Root.Elements("String").Select(element =>
                    new TLKStringRef(
                        int.Parse(element.Attribute("id")?.Value ?? throw new InvalidDataException("TLK String is missing its id attribute."), CultureInfo.InvariantCulture),
                        element.Value)).ToList();
                using var encoded = HuffmanCompression.SaveToTlkStream(entries);
                WriteOutput(outputPath, encoded.ToArray());
                Console.WriteLine($"OK {encoded.Length.ToString(CultureInfo.InvariantCulture)}");
                return 0;
            }

            var packagePath = Required(options, "package-path");
            var gameRoot = Required(options, "game-root");
            var oodleCache = Required(options, "oodle-cache");

            Directory.CreateDirectory(oodleCache);
            if (!OodleHelper.EnsureOodleDll(gameRoot, oodleCache))
                throw new InvalidOperationException("LEC could not locate oo2core_8_win64.dll. Check the selected LE3 installation.");

            MEPackageHandler.Initialize();
            var inputBytes = File.ReadAllBytes(inputPath);
            using var input = new MemoryStream(inputBytes, writable: false);

            byte[] outputBytes;
            switch (command)
            {
                case "decompress":
                {
                    using var package = MEPackageHandler.OpenMEPackageFromStream(input, packagePath);
                    using var decompressed = package.SaveToStream(compress: false);
                    outputBytes = decompressed.ToArray();
                    break;
                }
                case "serialize":
                {
                    var compress = bool.Parse(Required(options, "compress"));
                    using var package = MEPackageHandler.OpenMEPackageFromStream(input, packagePath);
                    using var serialized = package.SaveToStream(compress);
                    outputBytes = serialized.ToArray();

                    // Validate the exact on-disk representation before returning it
                    // to Rust. A successful SaveToStream alone is not proof that the
                    // emitted compressed package can be reopened by LEC.
                    using var validationStream = new MemoryStream(outputBytes, writable: false);
                    using var validationPackage = MEPackageHandler.OpenMEPackageFromStream(validationStream, packagePath);
                    break;
                }
                default:
                    throw new ArgumentException($"Unknown command '{command}'.");
            }

            WriteOutput(outputPath, outputBytes);
            Console.WriteLine($"OK {outputBytes.LongLength.ToString(CultureInfo.InvariantCulture)}");
            return 0;
        }
        catch (Exception exception)
        {
            Console.Error.WriteLine(exception.ToString());
            return 1;
        }
    }

    private static void RunMd5tVerify(string databasePath)
    {
        var bytes = File.ReadAllBytes(databasePath);
        using var stream = new MemoryStream(bytes, writable: false);
        using var reader = new BinaryReader(stream, Encoding.ASCII, leaveOpen: true);
        if (Encoding.ASCII.GetString(reader.ReadBytes(4)) != "MD5T")
            throw new InvalidDataException("Invalid MD5T magic.");
        var decompressedSize = reader.ReadInt32();
        if (decompressedSize <= 0 || decompressedSize > 128 * 1024 * 1024)
            throw new InvalidDataException("Invalid MD5T decompressed table size.");
        var compressed = reader.ReadBytes(checked((int)(stream.Length - stream.Position)));
        var tableBytes = LZMA.Decompress(compressed, (uint)decompressedSize);
        if (tableBytes.Length != decompressedSize)
            throw new InvalidDataException("MD5T decompressed table size mismatch.");

        using var table = new MemoryStream(tableBytes, writable: false);
        using var tableReader = new BinaryReader(table, Encoding.ASCII, leaveOpen: true);
        var nameCount = tableReader.ReadInt32();
        if (nameCount < 0 || nameCount > 1_000_000)
            throw new InvalidDataException("Invalid MD5T filename count.");
        var names = new List<string>(nameCount);
        for (var i = 0; i < nameCount; i++)
        {
            var nameBytes = new List<byte>();
            while (nameBytes.Count <= 4096)
            {
                var value = tableReader.ReadByte();
                if (value == 0) break;
                if (value > 0x7f)
                    throw new InvalidDataException("MD5T filename contains non-ASCII bytes.");
                nameBytes.Add(value);
            }
            if (nameBytes.Count > 4096)
                throw new InvalidDataException("MD5T filename exceeds the length limit.");
            names.Add(Encoding.ASCII.GetString(nameBytes.ToArray()));
        }

        var recordCount = tableReader.ReadInt32();
        if (recordCount < 0 || recordCount > 2_000_000)
            throw new InvalidDataException("Invalid MD5T record count.");
        for (var i = 0; i < recordCount; i++)
        {
            var index = tableReader.ReadInt32();
            var size = tableReader.ReadInt32();
            if (index < 0 || index >= names.Count || size < 0)
                throw new InvalidDataException("Invalid MD5T file record.");
            if (tableReader.ReadBytes(16).Length != 16)
                throw new InvalidDataException("Truncated MD5T hash.");
        }
        if (table.Position != table.Length)
            throw new InvalidDataException("MD5T table contains trailing bytes.");
        Console.WriteLine($"OK MD5T names={nameCount} records={recordCount} table={decompressedSize}");
    }

    private static void RunVdb2Verify(string databasePath)
    {
        var bytes = File.ReadAllBytes(databasePath);
        using var stream = new MemoryStream(bytes, writable: false);
        using var reader = new BinaryReader(stream, Encoding.ASCII, leaveOpen: true);
        if (Encoding.ASCII.GetString(reader.ReadBytes(4)) != "VDB2")
            throw new InvalidDataException("Invalid VDB2 magic.");
        var version = reader.ReadInt32();
        if (version != 1)
            throw new InvalidDataException($"Unsupported VDB2 version {version}.");
        var algorithm = reader.ReadByte();
        var hashLength = algorithm switch
        {
            0 => 16,
            1 => 32,
            _ => throw new InvalidDataException($"Unsupported VDB2 hash algorithm {algorithm}.")
        };
        var decompressedSize = reader.ReadInt32();
        if (decompressedSize <= 0 || decompressedSize > 128 * 1024 * 1024)
            throw new InvalidDataException("Invalid VDB2 decompressed table size.");
        var compressed = reader.ReadBytes(checked((int)(stream.Length - stream.Position)));
        var tableBytes = LZMA.Decompress(compressed, (uint)decompressedSize);
        if (tableBytes.Length != decompressedSize)
            throw new InvalidDataException("VDB2 decompressed table size mismatch.");

        using var table = new MemoryStream(tableBytes, writable: false);
        using var tableReader = new BinaryReader(table, Encoding.ASCII, leaveOpen: true);
        var nameCount = tableReader.ReadInt32();
        if (nameCount < 0 || nameCount > 1_000_000)
            throw new InvalidDataException("Invalid VDB2 filename count.");
        var names = new List<string>(nameCount);
        for (var i = 0; i < nameCount; i++)
        {
            var nameBytes = new List<byte>();
            while (nameBytes.Count <= 4096)
            {
                var value = tableReader.ReadByte();
                if (value == 0) break;
                if (value > 0x7f)
                    throw new InvalidDataException("VDB2 filename contains non-ASCII bytes.");
                nameBytes.Add(value);
            }
            if (nameBytes.Count > 4096)
                throw new InvalidDataException("VDB2 filename exceeds the length limit.");
            var name = Encoding.ASCII.GetString(nameBytes.ToArray());
            if (string.IsNullOrWhiteSpace(name) || name.StartsWith('/') || name.Contains("../") || name.Contains("..\\"))
                throw new InvalidDataException($"Unsafe VDB2 filename: {name}");
            names.Add(name);
        }

        var recordCount = tableReader.ReadInt32();
        if (recordCount != nameCount)
            throw new InvalidDataException("VDB2 record count does not match filename count.");
        var seen = new HashSet<int>();
        for (var i = 0; i < recordCount; i++)
        {
            var index = tableReader.ReadInt32();
            var size = tableReader.ReadInt32();
            if (index < 0 || index >= names.Count || !seen.Add(index) || size < 0)
                throw new InvalidDataException("Invalid VDB2 file record.");
            var hash = tableReader.ReadBytes(hashLength);
            if (hash.Length != hashLength)
                throw new InvalidDataException("Truncated VDB2 file hash.");
        }
        if (table.Position != table.Length)
            throw new InvalidDataException("VDB2 table contains trailing bytes.");
        Console.WriteLine($"OK VDB2 algorithm={(algorithm == 0 ? "MD5" : "SHA256")} entries={recordCount} table={decompressedSize}");
    }

    private static void RunMilanAutoToc(string targetRoot)
    {
        var root = Path.GetFullPath(targetRoot);
        if (!Directory.Exists(root) || (File.GetAttributes(root) & FileAttributes.ReparsePoint) != 0)
            throw new InvalidDataException("LMP target root must be an existing, non-linked directory.");

        var multiplayerExecutable = Path.Combine(root, "Binaries", "Win64", "MassEffectMultiplayer.exe");
        var cookedDirectory = Path.Combine(root, "BioGame", "CookedPCConsole");
        var shadersDirectory = Path.Combine(root, "Engine", "Shaders");
        if (!File.Exists(multiplayerExecutable) || !Directory.Exists(cookedDirectory) || !Directory.Exists(shadersDirectory))
            throw new InvalidDataException("LMP target is missing required executable, CookedPCConsole, or Engine/Shaders content.");

        // TOCCreator recursively enumerates BioGame and DLC folders. Reject all
        // reparse points first so it cannot follow a symlink outside staging.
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

        TOCCreator.CreateTOCForGame(MEGame.LMP, null, root);
    }

    private static byte[] SerializeTlkXml(ME2ME3TalkFile tlk)
    {
        using var stream = new MemoryStream();
        using (var writer = XmlWriter.Create(stream, new XmlWriterSettings
        {
            Encoding = new UTF8Encoding(false),
            Indent = true,
            NewLineChars = "\n",
            NewLineHandling = NewLineHandling.Entitize
        }))
        {
            writer.WriteStartElement("tlkFile");
            foreach (var entry in tlk.StringRefs)
            {
                writer.WriteStartElement("String");
                writer.WriteAttributeString("id", entry.StringID.ToString(CultureInfo.InvariantCulture));
                writer.WriteString(entry.StringID < 0
                    ? entry.Flags.ToString(CultureInfo.InvariantCulture)
                    : entry.Data ?? string.Empty);
                writer.WriteEndElement();
            }
            writer.WriteEndElement();
        }
        return stream.ToArray();
    }

    private static void WriteOutput(string outputPath, byte[] outputBytes)
    {
        var outputDirectory = Path.GetDirectoryName(Path.GetFullPath(outputPath));
        if (!string.IsNullOrEmpty(outputDirectory))
            Directory.CreateDirectory(outputDirectory);
        File.WriteAllBytes(outputPath, outputBytes);
    }

    private static Dictionary<string, string> Parse(string[] args)
    {
        var result = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        if (args.Length == 0)
            throw new ArgumentException("Expected decompress or serialize command.");
        result["command"] = args[0];
        for (var index = 1; index < args.Length; index += 2)
        {
            if (!args[index].StartsWith("--", StringComparison.Ordinal) || index + 1 >= args.Length)
                throw new ArgumentException($"Invalid argument near '{args[index]}'.");
            var key = args[index][2..];
            if (!result.TryAdd(key, args[index + 1]))
                throw new ArgumentException($"Duplicate argument '{key}'.");
        }
        return result;
    }

    private static string Required(Dictionary<string, string> options, string key) =>
        options.Remove(key, out var value) && !string.IsNullOrWhiteSpace(value)
            ? value
            : throw new ArgumentException($"Missing --{key}.");
}

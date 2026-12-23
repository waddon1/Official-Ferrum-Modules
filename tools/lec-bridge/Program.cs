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

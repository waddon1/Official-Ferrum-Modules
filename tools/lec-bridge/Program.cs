using System.Globalization;
using LegendaryExplorerCore.Compression;
using LegendaryExplorerCore.Packages;

internal static class Program
{
    private static int Main(string[] args)
    {
        try
        {
            var options = Parse(args);
            var command = options.Remove("command", out var value) ? value : throw new ArgumentException("Missing command.");
            var packagePath = Required(options, "package-path");
            var inputPath = Required(options, "input");
            var outputPath = Required(options, "output");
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

            var outputDirectory = Path.GetDirectoryName(Path.GetFullPath(outputPath));
            if (!string.IsNullOrEmpty(outputDirectory))
                Directory.CreateDirectory(outputDirectory);
            File.WriteAllBytes(outputPath, outputBytes);
            Console.WriteLine($"OK {outputBytes.LongLength.ToString(CultureInfo.InvariantCulture)}");
            return 0;
        }
        catch (Exception exception)
        {
            Console.Error.WriteLine(exception.ToString());
            return 1;
        }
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

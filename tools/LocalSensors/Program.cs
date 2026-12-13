using System.Globalization;
using System.Net;
using System.Security.Cryptography;
using System.Text;
using LibreHardwareMonitor.Hardware;
using LibreHardwareMonitor.Hardware.Storage;
using DiskInfoToolkit;

var builder = WebApplication.CreateSlimBuilder(args);
builder.WebHost.ConfigureKestrel(options => options.Listen(IPAddress.Loopback, 8085));
var app = builder.Build();

var computer = new Computer
{
    IsCpuEnabled = true,
    IsGpuEnabled = true,
    IsMotherboardEnabled = true,
    IsStorageEnabled = true,
    IsControllerEnabled = true,
};
computer.Open();
var sampleLock = new object();
SensorNode[] latest = [];
var sampledAt = DateTimeOffset.MinValue;
app.MapGet("/data.json", () =>
{
    lock (sampleLock)
    {
        if (DateTimeOffset.UtcNow - sampledAt >= TimeSpan.FromSeconds(4))
        {
            latest = computer.Hardware.Select(ReadHardware).ToArray();
            sampledAt = DateTimeOffset.UtcNow;
        }
        return Results.Json(new SensorNode("Local sensors", latest), SensorJson.Options);
    }
});
try
{
    app.Run();
}
finally
{
    computer.Close();
}

static SensorNode ReadHardware(IHardware hardware)
{
    hardware.Update();
    var groups = hardware.Sensors.Where(sensor => sensor.Value is not null)
        .GroupBy(sensor => sensor.SensorType)
        .Select(group => new SensorNode(group.Key.ToString(), group.Select(ReadSensor).ToArray()));
    var children = groups.Concat(hardware.SubHardware.Select(ReadHardware)).ToList();
    if (hardware is StorageDevice storage)
    {
        var counts = storage.Storage.Smart.SmartAttributes
            .Select(attribute => (Attribute: attribute, Label: attribute.Info.Type.ToString() switch
            {
                "MediaAndDataIntegrityErrors" => "Media and Data Integrity Errors",
                "UncorrectableErrors" => "Uncorrectable Error Count",
                "ReallocatedSectorsCount" => "Reallocated Sectors Count",
                _ => null,
            }))
            .Where(item => item.Label is not null)
            .Select(item => new SensorNode(item.Label!, [],
                $"{storage.Identifier}/smartcounter/{item.Attribute.Info.ID}",
                "SmartCounter", item.Attribute.Attribute.RawValueULong.ToString(CultureInfo.InvariantCulture)))
            .ToArray();
        if (counts.Length > 0)
            children.Add(new SensorNode("SMART Counters", counts));
    }
    return new SensorNode(hardware.Name, children.ToArray(),
        HardwareType: hardware.HardwareType.ToString(), StorageKey: GetStorageKey(hardware));
}

static string? GetStorageKey(IHardware hardware)
{
    if (hardware is not StorageDevice device ||
        string.IsNullOrWhiteSpace(device.Storage.SerialNumber))
        return null;

    var serial = device.Storage.SerialNumber.Trim();
    return Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes($"{device.Name}\n{serial}")));
}

static SensorNode ReadSensor(ISensor sensor)
{
    string unit = sensor.SensorType switch
    {
        SensorType.Temperature => " °C",
        SensorType.Clock => " MHz",
        SensorType.Fan => " RPM",
        SensorType.Power => " W",
        SensorType.Level => " %",
        _ => "",
    };
    float? raw = sensor.Value is float value && float.IsFinite(value) ? value : null;
    return new SensorNode(sensor.Name, [], sensor.Identifier.ToString(), sensor.SensorType.ToString(),
        raw?.ToString("0.##", CultureInfo.InvariantCulture) + unit, raw);
}

record SensorNode(string Text, SensorNode[] Children, string? SensorId = null, string? Type = null,
    string? Value = null, float? RawValue = null, string? HardwareType = null, string? StorageKey = null);

static class SensorJson
{
    public static readonly System.Text.Json.JsonSerializerOptions Options = new()
    {
        DefaultIgnoreCondition = System.Text.Json.Serialization.JsonIgnoreCondition.WhenWritingNull,
    };
}

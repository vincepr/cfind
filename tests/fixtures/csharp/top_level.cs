using Microsoft.AspNetCore.Builder;

var builder = WebApplication.CreateBuilder(args);
builder.Services.AddDbContext<ShopContext>(options => options.UseSqlServer("..."));
builder.Services.Configure<ShopOptions>(o => { o.Name = "}"; });
var app = builder.Build();

if (app.Environment.IsDevelopment())
{
    app.UseSwagger();
}
else
{
    app.UseHsts();
}

app.MapGet("/orders/{id}", async (int id, IOrders orders) =>
{
    var order = await orders.FindAsync(id);
    return order is null ? Results.NotFound() : Results.Ok(order);
});
foreach (var name in new[] { "a", "b" }) { Register(name); }
await app.RunAsync();
var (width, rows) = Measure("a");
(width, rows) = Measure("}");
return 0;

(int Width, int[] Rows) Measure(string name)
{
    return (name.Length, [1]);
}

static void Register(string name)
{
    Console.WriteLine(name);
}

public partial class Program { public static int Count { get; } }
record OrderDto(int Id, string Name);
namespace Shop { class ShopOptions { public string Name { get; set; } } }

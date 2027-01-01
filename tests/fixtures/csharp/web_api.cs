using MediatR;
using Microsoft.AspNetCore.Mvc;

namespace Shop.Api.Controllers;

/// <summary>Orders.</summary>
[ApiController]
[Route("api/v{version:apiVersion}/[controller]")]
[Authorize(Policy = "Orders", AuthenticationSchemes = $"{Schemes.Bearer},{Schemes.Cookie}")]
public sealed class OrdersController(ISender sender, ILogger<OrdersController> logger) : ControllerBase
{
    [HttpGet("{id:int}", Name = nameof(Get))]
    [ProducesResponseType(typeof(OrderDto), StatusCodes.Status200OK)]
    public async Task<ActionResult<OrderDto>> Get([FromRoute] int id, CancellationToken token)
        => await sender.Send(new GetOrder.Query(id), token) is { } order ? Ok(order) : NotFound();

    [HttpPost]
    public async Task<IActionResult> Create([FromBody, Required] CreateOrderRequest request)
    {
        logger.LogInformation("Creating {@Request}", request);
        var result = await sender.Send(request.ToCommand());
        return result.Match<IActionResult>(
            id => CreatedAtAction(nameof(Get), new { id }, null),
            errors => Problem(string.Join("; ", errors)));
    }
}

public static class GetOrder
{
    public sealed record Query(int Id) : IRequest<OrderDto?>;

    internal sealed class Validator : AbstractValidator<Query>
    {
        public Validator()
        {
            RuleFor(x => x.Id).GreaterThan(0).WithMessage("'{PropertyName}' must be positive");
        }
    }

    internal sealed class Handler(ShopContext db) : IRequestHandler<Query, OrderDto?>
    {
        public Task<OrderDto?> Handle(Query request, CancellationToken cancellationToken) =>
            db.Orders
                .Where(o => o.Id == request.Id)
                .Select(o => new OrderDto { Id = o.Id, Lines = o.Lines.Select(l => l.Name).ToList() })
                .SingleOrDefaultAsync(cancellationToken);
    }
}

public class ShopContext : DbContext
{
    public ShopContext(DbContextOptions<ShopContext> options) : base(options) { }

    public DbSet<Order> Orders => Set<Order>();
    public virtual DbSet<Customer> Customers { get; set; } = null!;

    protected override void OnModelCreating(ModelBuilder modelBuilder)
    {
        modelBuilder.Entity<Order>(entity =>
        {
            entity.HasKey(e => e.Id).HasName("PK_Orders");
            entity.Property(e => e.Total).HasColumnType("decimal(18, 2)");
        });
    }
}

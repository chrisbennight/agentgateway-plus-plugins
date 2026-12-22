// Demo data for the MongoDB MCP server. MongoDB runs this file once, when its database is empty.
db = db.getSiblingDB("shop");
db.orders.insertMany([
  { _id: 1, item: "desk", total: NumberDecimal("249.50"), status: "open", tags: ["office"], address: { city: "Oslo" }, note: null },
  { _id: 2, item: "lamp", total: NumberDecimal("39.95"), status: "shipped", tags: ["office", "light"], address: { city: "Lima" }, note: "gift" },
  { _id: 3, item: "chair", total: NumberDecimal("120.00"), status: "open", tags: ["office"], address: { city: "Oslo" }, note: "two parcels" },
  { _id: 4, item: "tent", total: NumberDecimal("310.25"), status: "open", tags: ["outdoor"], address: { city: "Quito" }, note: null },
  { _id: 5, item: "stool", total: NumberDecimal("99.25"), status: "open", tags: ["office"], address: { city: "Oslo" }, note: null },
  { _id: 6, item: "shelf", total: NumberDecimal("99.50"), status: "open", tags: ["office"], address: { city: null }, note: "address to follow" },
]);

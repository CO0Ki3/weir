// Stands in for the test suite of an application. Usage: npm start -- url base|branch
import { DataTypes, Op, Sequelize } from "sequelize";
import { SequelizeStorage, Umzug } from "umzug";

const [url, side] = process.argv.slice(2);
// The package takes the word before `://` for the database.
const db = new Sequelize(url, { logging: false });

const id = { type: DataTypes.INTEGER, primaryKey: true, autoIncrement: true };
const migrations = [
  {
    name: "1_tables",
    async up({ context: q }) {
      await q.createTable("users", { id, email: { type: DataTypes.STRING(100), allowNull: false, unique: true } });
      await q.createTable("orders", {
        id,
        user_id: { type: DataTypes.INTEGER, allowNull: false, references: { model: "users", key: "id" } },
        status: { type: DataTypes.STRING(20), allowNull: false },
        created_at: { type: DataTypes.DATE, allowNull: false },
      });
      await q.addIndex("orders", ["user_id", "created_at"], { name: "idx_user_created" });
    },
  },
  {
    name: "2_shorten_index",
    async up({ context: q }) {
      await q.addIndex("orders", ["user_id"], { name: "idx_user" });
      await q.removeIndex("orders", "idx_user_created");
    },
  },
];
await new Umzug({
  migrations: side === "branch" ? migrations : migrations.slice(0, 1),
  context: db.getQueryInterface(), storage: new SequelizeStorage({ sequelize: db }), logger: undefined,
}).up();

const plain = { timestamps: false };
const User = db.define("User", { email: DataTypes.STRING(100) }, { ...plain, tableName: "users" });
const Order = db.define("Order", {
  status: DataTypes.STRING(20), createdAt: { type: DataTypes.DATE, field: "created_at" }, userId: { type: DataTypes.INTEGER, field: "user_id" },
}, { ...plain, tableName: "orders" });
User.hasMany(Order, { foreignKey: "userId", as: "orders" });
Order.belongsTo(User, { foreignKey: "userId", as: "user" });

const email = "a@example.com";
const user = await User.create({ email });
await User.upsert({ email }, { conflictFields: url.startsWith("mysql") ? undefined : ["email"] });
await Order.bulkCreate([1, 2].map(() => ({ userId: user.id, status: "PAID", createdAt: new Date() })));
await User.findOne({ where: { email } });
await Order.findAll({ where: { userId: user.id }, order: [["createdAt", "DESC"]], limit: 20 });
await User.findAll({ where: { id: user.id }, include: "orders" });
await User.findAll({ where: { id: user.id }, include: "orders", limit: 10 });
await Order.findAll({ where: { status: "PAID" }, include: { association: "user", where: { email } } });
await Order.findAll({ where: { id: [1, 2, 3] } });
await Order.update({ status: "SHIPPED" }, { where: { id: 1 } });
await Order.destroy({ where: { id: 2 } });
if (side === "branch") await Order.count({ where: { status: { [Op.like]: "%AI%" } } });
await db.close();

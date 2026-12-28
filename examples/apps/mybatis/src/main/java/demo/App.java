package demo;

import java.util.HashMap;
import java.util.List;
import java.util.Map;
import org.apache.ibatis.builder.xml.XMLMapperBuilder;
import org.apache.ibatis.datasource.unpooled.UnpooledDataSource;
import org.apache.ibatis.io.Resources;
import org.apache.ibatis.mapping.Environment;
import org.apache.ibatis.session.Configuration;
import org.apache.ibatis.session.SqlSessionFactoryBuilder;
import org.apache.ibatis.transaction.jdbc.JdbcTransactionFactory;
import org.flywaydb.core.Flyway;

/** Stands in for the test suite of an application. Usage: App jdbc-url user base|branch */
public class App {
    public static void main(String[] args) throws Exception {
        String url = args[0], login = args[1], side = args[2];
        boolean mysql = url.startsWith("jdbc:mysql");
        Flyway.configure().dataSource(url, login, "").target(side.equals("base") ? "1" : "2")
                .placeholders(Map.of(
                        "id", mysql ? "int AUTO_INCREMENT PRIMARY KEY" : "serial PRIMARY KEY",
                        "time", mysql ? "datetime" : "timestamptz",
                        "on_orders", mysql ? "ON orders" : ""))
                .load().migrate();

        var source = new UnpooledDataSource(mysql ? "com.mysql.cj.jdbc.Driver" : "org.postgresql.Driver", url, login, "");
        var config = new Configuration(new Environment("test", new JdbcTransactionFactory(), source));
        String mapper = "mappers/ShopMapper.xml";
        new XMLMapperBuilder(Resources.getResourceAsStream(mapper), config, mapper, config.getSqlFragments()).parse();
        try (var session = new SqlSessionFactoryBuilder().build(config).openSession(true)) {
            String email = "a@example.com";
            session.insert("shop.addUser", Map.of("email", email));
            int user = session.selectOne("shop.userByEmail", Map.of("email", email));
            var order = Map.of("userId", user, "status", "PAID");
            session.insert("shop.addOrders", Map.of("orders", List.of(order, order)));
            session.selectList("shop.recentOrders", Map.of("userId", user));
            var byEmail = new HashMap<String, Object>(Map.of("email", email, "status", "PAID"));
            byEmail.put("ids", null);
            session.selectList("shop.findOrders", byEmail);
            session.selectList("shop.findOrders", Map.of("ids", List.of(1, 2, 3), "email", email, "status", "PAID"));
            session.update("shop.changeOrder", Map.of("id", 1, "status", "SHIPPED"));
            session.delete("shop.removeOrder", Map.of("id", 2));
        }
    }
}

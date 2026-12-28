package demo;

import jakarta.persistence.*;
import java.sql.DriverManager;
import java.time.LocalDateTime;
import java.util.List;
import liquibase.Contexts;
import liquibase.Liquibase;
import liquibase.database.DatabaseFactory;
import liquibase.database.jvm.JdbcConnection;
import liquibase.resource.ClassLoaderResourceAccessor;
import org.hibernate.cfg.Configuration;

/** Stands in for the test suite of an application. Usage: App jdbc-url user base|branch */
public class App {
    @Entity(name = "User") @Table(name = "users")
    public static class User {
        @Id @GeneratedValue(strategy = GenerationType.IDENTITY) Long id;
        String email;
    }

    @Entity(name = "Order") @Table(name = "orders")
    public static class Order {
        @Id @GeneratedValue(strategy = GenerationType.IDENTITY) Long id;
        @ManyToOne(fetch = FetchType.LAZY) @JoinColumn(name = "user_id") User user;
        String status;
        @Column(name = "created_at") LocalDateTime createdAt;
    }

    public static void main(String[] args) throws Exception {
        String url = args[0], login = args[1], side = args[2];
        String password = System.getenv().getOrDefault("DB_PASSWORD", "");
        try (var connection = DriverManager.getConnection(url, login, password)) {
            var database = DatabaseFactory.getInstance()
                    .findCorrectDatabaseImplementation(new JdbcConnection(connection));
            new Liquibase("changelog.yaml", new ClassLoaderResourceAccessor(), database).update(new Contexts(side));
        }
        var config = new Configuration().addAnnotatedClass(User.class).addAnnotatedClass(Order.class)
                .setProperty("hibernate.connection.url", url)
                .setProperty("hibernate.connection.username", login)
                .setProperty("hibernate.connection.password", password);
        config.setStatementInspector(new CallerComment("demo."));
        try (var factory = config.buildSessionFactory()) {
            factory.inTransaction(s -> {
                var user = new User();
                user.email = "a@example.com";
                s.persist(user);
                var order = new Order();
                order.user = user;
                order.status = "PAID";
                order.createdAt = LocalDateTime.now();
                s.persist(order);
            });
            factory.inTransaction(s -> {
                s.createQuery("from User u where u.email = :e", User.class).setParameter("e", "a@example.com").list();
                for (long id = 1; id <= 2; id++) {
                    s.createQuery("from Order o where o.user.id = :u order by o.createdAt desc", Order.class)
                            .setParameter("u", id).setMaxResults(20).list();
                }
                s.createQuery("select o.id from Order o join o.user u where u.email = :e and o.status = 'PAID'", Long.class)
                        .setParameter("e", "a@example.com").list();
                s.createQuery("from Order o where o.id in :ids", Order.class).setParameter("ids", List.of(1L)).list();
                s.createQuery("from Order o where o.id in :ids", Order.class).setParameter("ids", List.of(1L, 2L, 3L)).list();
                if (side.equals("branch")) {
                    s.createQuery("select count(o) from Order o where o.status like :s", Long.class)
                            .setParameter("s", "%AI%").getSingleResult();
                }
            });
        }
    }
}

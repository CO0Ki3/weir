// Compares what `weir mybatis` writes with what MyBatis builds from the same mappers.
//
//   weir mybatis tests/mybatis > mappers.sql
//   java -cp mybatis.jar tests/mybatis/Check.java mappers.sql tests/mybatis/*.xml
import java.nio.file.*;
import java.util.*;
import java.util.regex.*;
import org.apache.ibatis.builder.xml.XMLMapperBuilder;
import org.apache.ibatis.session.Configuration;

class Check {
    static String plain(String sql) {
        return sql.replaceAll("\\?(?=\\w)", "? ").replaceAll("\\s+", " ").replaceAll("\\s*([(),])\\s*", "$1").trim();
    }

    public static void main(String[] args) throws Exception {
        var ours = new HashMap<String, String>();
        var entry = Pattern.compile("-- name: ([^\\n]+)\\n-- from: [^\\n]*\\n(.*?)\\n;\\n", Pattern.DOTALL);
        for (var m = entry.matcher(Files.readString(Path.of(args[0]))); m.find();) ours.put(m.group(1), plain(m.group(2)));

        var config = new Configuration();
        config.setDatabaseId("mysql");
        for (var file : Arrays.copyOfRange(args, 1, args.length)) {
            try (var in = Files.newInputStream(Path.of(file))) {
                new XMLMapperBuilder(in, config, file, config.getSqlFragments()).parse();
            }
        }
        var ids = List.of(1, 2);
        var orders = List.of(Map.of("userId", 1, "status", "PAID"), Map.of("userId", 2, "status", "PAID"));
        Map<String, Object> all = new HashMap<>(Map.of("userId", 1, "status", "PAID", "from", "a", "to", "b", "ids", ids,
                "limit", 20, "offset", 0, "memo", "x", "id", 1, "value", "v"));
        all.putAll(Map.of("orders", orders, "before", "a", "email", "x", "year", "mybatis_year"));
        var cases = new LinkedHashMap<String, Map<String, Object>>();
        for (var id : List.of("shop.OrderMapper.find", "shop.OrderMapper.ofOwner", "shop.OrderMapper.change", "shop.OrderMapper.ship",
                "shop.OrderMapper.addAll", "shop.OrderMapper.add", "shop.OrderMapper.removeOld", "shop.UserMapper.today",
                "shop.UserMapper.list", "shop.UserMapper.withOrders", "shop.UserMapper.fromTable", "shop.Edges.leading", "shop.Edges.suffixes",
                "shop.Edges.words", "shop.Edges.nested", "shop.Edges.text", "shop.Edges.lone", "shop.Edges.empty")) cases.put(id, Map.of());
        cases.put("shop.OrderMapper.search[by == 'status']", Map.of("by", "status"));
        cases.put("shop.OrderMapper.search[by == 'memo']", Map.of("by", "memo"));
        cases.put("shop.OrderMapper.search[otherwise]", Map.of("by", "other"));
        cases.put("shop.OrderMapper.sorted[sort == 'new']", Map.of("sort", "new"));
        cases.put("shop.OrderMapper.sorted[sort == 'old']", Map.of("sort", "old"));

        cases.put("shop.Edges.deep[by == 'first'; kind == 'paid']", Map.of("by", "first", "kind", "paid"));
        cases.put("shop.Edges.deep[by == 'second'; kind == 'open']", Map.of("by", "second", "kind", "open"));

        cases.put("shop.Edges.guest[uid != null and uid != '']", Map.of("uid", 1));
        cases.put("shop.Edges.guest[uid == null or uid == '']", Map.of("uid", ""));
        cases.put("shop.Edges.flag[newest]", Map.of("newest", true));
        cases.put("shop.Edges.flag[!newest]", Map.of("newest", false));
        for (var id : List.of("shop.Edges.joined", "shop.Edges.foreign", "shop.Edges.first", "shop.Edges.plainList", "shop.Edges.words2",
                "shop.Edges.quotes", "shop.Edges.stock", "shop.Edges.vendor")) cases.put(id, Map.of("uid", 2));

        int wrong = 0;
        for (var c : cases.entrySet()) {
            var given = new HashMap<String, Object>(all);
            given.putAll(c.getValue());
            // One statement has a missing fragment on purpose, which is not to stop the others.
            var theirs = plain(config.getMappedStatement(c.getKey().replaceAll("\\[.*", ""), false).getBoundSql(given).getSql());
            if (!theirs.equals(ours.get(c.getKey()))) {
                wrong++;
                System.out.println("WRONG " + c.getKey() + "\n  mybatis: " + theirs + "\n  weir:    " + ours.get(c.getKey()));
            }
        }
        System.out.println(cases.size() + " statements compared with MyBatis, " + wrong + " differ");
        System.exit(wrong == 0 ? 0 : 1);
    }
}

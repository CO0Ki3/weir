import java.io.PrintStream;
import java.io.StringWriter;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import liquibase.Contexts;
import liquibase.LabelExpression;
import liquibase.Liquibase;
import liquibase.database.Database;
import liquibase.database.DatabaseFactory;
import liquibase.resource.DirectoryResourceAccessor;
import liquibase.resource.ResourceAccessor;

/**
 * Lets Liquibase write the SQL of changelogs without a database, for scripts/fuzz_liquibase.py.
 * Arguments: folders separated by commas, the changelog in each, contexts, and databases.
 * The SQL goes to DATABASE.out.sql in the folder, or an error behind "-- ERROR".
 */
public class LiquibaseSql {
  public static void main(String[] args) throws Exception {
    System.setOut(new PrintStream(PrintStream.nullOutputStream()));
    java.util.logging.LogManager.getLogManager().reset();
    for (String folder : args[0].split(",")) {
      for (int i = 3; i < args.length; i++) {
        Path path = Paths.get(folder);
        StringWriter out = new StringWriter();
        try {
          ResourceAccessor files = new DirectoryResourceAccessor(path);
          String history = Files.createTempDirectory("liquibase").resolve("history.csv").toString();
          String url = "offline:" + args[i] + "?outputLiquibaseSql=none&changeLogFile=" + history;
          Database database = DatabaseFactory.getInstance().openDatabase(url, null, null, null, files);
          new Liquibase(args[1], files, database).update(new Contexts(args[2]), new LabelExpression(), out);
        } catch (Throwable e) {
          while (e.getCause() != null) e = e.getCause();
          out = new StringWriter();
          out.write("-- ERROR " + String.valueOf(e.getMessage()).replaceAll("\\s+", " "));
        }
        Files.writeString(path.resolve(args[i] + ".out.sql"), out.toString());
      }
    }
  }
}

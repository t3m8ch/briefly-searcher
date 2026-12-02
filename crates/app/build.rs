fn main() {
    // Макрос migrations! читает каталог при компиляции. Отслеживаем каталог,
    // чтобы новый файл миграции тоже вызвал пересборку.
    println!("cargo:rerun-if-changed=database/migrations");
}

<?php

use yii\db\Migration;

class m240101_000000_create_user_and_post extends Migration
{
    public function safeUp()
    {
        $this->createTable('{{%user}}', [
            'id' => $this->primaryKey(),
            'username' => $this->string(64)->notNull()->unique(),
            'auth_key' => $this->string(32),
        ]);
        $this->createTable('{{%post}}', [
            'id' => $this->primaryKey(),
            'title' => $this->string()->notNull()->comment('Post title'),
            'body' => $this->text(),
            'author_id' => $this->integer()->notNull(),
            'draft' => $this->boolean()->defaultValue(true),
        ]);
    }

    public function safeDown()
    {
        $this->dropTable('{{%post}}');
        $this->dropTable('{{%user}}');
    }
}

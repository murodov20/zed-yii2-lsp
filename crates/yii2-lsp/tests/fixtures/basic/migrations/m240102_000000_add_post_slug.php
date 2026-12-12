<?php

use yii\db\Migration;

class m240102_000000_add_post_slug extends Migration
{
    public function up()
    {
        $this->addColumn('{{%post}}', 'slug', $this->string(128));
        $this->dropColumn('{{%post}}', 'draft');
    }
}
